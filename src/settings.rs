//! Native centered 2-pane macOS Settings window (100% pure Rust + AppKit).

use std::cell::RefCell;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBackingStoreType, NSBezelStyle, NSButton, NSButtonType, NSColor, NSColorWell, NSControl,
    NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventMask, NSEventModifierFlags,
    NSFont, NSFontWeightBold, NSFontWeightMedium, NSFontWeightSemibold, NSPopUpButton,
    NSScrollView, NSSlider, NSTextField, NSView, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};

use crate::app_state::{AppAction, AppState, ShortcutField};
use crate::i18n::{
    UiLang, audio_source_long_label, bg_preset_label, loopback_device_display, stt_lang_label,
    system_ui_lang_option_label, target_lang_label, tr,
};
use crate::macos_helpers::{hex_from_ns_color, ns_color_hex, selected_screen_frame};
use crate::permissions::{
    MicAuthStatus, check_permissions, granted_status_text, microphone_auth_status,
    open_privacy_pane, request_microphone_access_once, request_screen_capture_access_once, wrap_lines,
};
use crate::prefs::{
    BG_PRESETS, FONT_CHOICES, OCR_SENSITIVITY_DEFAULT, OCR_SENSITIVITY_MAX, RECORD_DATETIME_PRESETS,
    RECORD_FILE_FORMATS, VAD_THRESHOLD_DEFAULT, VAD_THRESHOLD_MAX, VAD_THRESHOLD_MIN,
    format_shortcut_display,
};
use crate::transcript::build_record_filename;

const WIN_W: f64 = 780.0;
const WIN_H: f64 = 560.0;
const SIDEBAR_W: f64 = 190.0;

fn tab_titles(lang: UiLang) -> [&'static str; 7] {
    [
        tr(lang, "일반", "一般", "General"),
        tr(lang, "음성 인식", "音声認識", "Speech Recognition"),
        tr(lang, "화면 OCR", "画面OCR", "Screen OCR"),
        tr(lang, "녹취록 · 기록", "文字起こし・記録", "Transcript & Logs"),
        tr(lang, "단축키", "ショートカット", "Shortcuts"),
        tr(lang, "시스템 권한 설정", "システム権限設定", "System Permissions"),
        tr(lang, "초기화", "リセット", "Reset"),
    ]
}

// ---------------------------------------------------------------------------
// FlippedView helper so AppKit controls lay out cleanly top-to-bottom
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    pub struct FlippedView;

    unsafe impl NSObjectProtocol for FlippedView {}

    impl FlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl FlippedView {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

// ---------------------------------------------------------------------------
// SettingsActionHub: maps NSControl tag -> Rust closure
// ---------------------------------------------------------------------------

type ControlCallback = Rc<dyn Fn(&NSObject)>;

pub struct ActionHubIvars {
    callbacks: RefCell<Vec<ControlCallback>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ActionHubIvars]
    pub struct SettingsActionHub;

    unsafe impl NSObjectProtocol for SettingsActionHub {}

    impl SettingsActionHub {
        #[unsafe(method(onControl:))]
        fn on_control(&self, sender: &NSObject) {
            self.dispatch_control(sender);
        }

        #[unsafe(method(controlTextDidChange:))]
        fn control_text_did_change(&self, note: &NSObject) {
            let sender: Option<Retained<NSObject>> = unsafe { msg_send![note, object] };
            if let Some(s) = sender {
                self.dispatch_control(&s);
            }
        }
    }
);

impl SettingsActionHub {
    fn dispatch_control(&self, sender: &NSObject) {
        let tag: isize = unsafe { msg_send![sender, tag] };
        let cb = if tag >= 0 {
            self.ivars().callbacks.borrow().get(tag as usize).cloned()
        } else {
            None
        };
        if let Some(cb) = cb {
            cb(sender);
        }
    }
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ActionHubIvars {
            callbacks: RefCell::new(Vec::new()),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn clear(&self) {
        self.ivars().callbacks.borrow_mut().clear();
    }

    fn bind<F: Fn(&NSObject) + 'static>(&self, ctrl: &NSControl, f: F) {
        let idx = {
            let mut cbs = self.ivars().callbacks.borrow_mut();
            let idx = cbs.len() as isize;
            cbs.push(Rc::new(f));
            idx
        };
        ctrl.setTag(idx);
        unsafe {
            ctrl.setTarget(Some(self));
            ctrl.setAction(Some(sel!(onControl:)));
        }
    }

    fn bind_text<F: Fn(String) + 'static>(&self, field: &NSTextField, f: F) {
        self.bind(field, move |sender| {
            let val: Retained<NSString> = unsafe { msg_send![sender, stringValue] };
            f(val.to_string());
        });
        unsafe {
            let _: () = msg_send![field, setDelegate: self];
        }
    }
}

// ---------------------------------------------------------------------------
// SettingsWindow
// ---------------------------------------------------------------------------

pub struct SettingsWindow {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    sidebar_view: Retained<FlippedView>,
    detail_view: Retained<FlippedView>,
    hub: Retained<SettingsActionHub>,
    active_tab: Rc<RefCell<usize>>,
    recording_shortcut: Rc<RefCell<Option<ShortcutField>>>,
    on_action: Rc<Box<dyn Fn(AppAction)>>,
    on_tab_change: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
    _key_monitor: RefCell<Option<Retained<AnyObject>>>,
}

impl SettingsWindow {
    pub fn new(mtm: MainThreadMarker, on_action: impl Fn(AppAction) + 'static) -> Self {
        let screen = selected_screen_frame(mtm, 0);
        let rect = CGRect::new(
            CGPoint::new(
                screen.origin.x + (screen.size.width - WIN_W) / 2.0,
                screen.origin.y + (screen.size.height - WIN_H) / 2.0,
            ),
            CGSize::new(WIN_W, WIN_H),
        );

        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setTitle(&NSString::from_str("Scripter 설정"));
        unsafe { window.setReleasedWhenClosed(false) };
        window.setLevel(4); // Slightly above floating overlay so Settings is always accessible
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );

        let root = FlippedView::new(mtm, CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(WIN_W, WIN_H)));
        root.setWantsLayer(true);

        let sidebar = FlippedView::new(
            mtm,
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(SIDEBAR_W, WIN_H)),
        );
        sidebar.setWantsLayer(true);
        unsafe {
            if let Some(layer) = sidebar.layer() {
                let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.5, 0.5, 0.55, 0.08).CGColor();
                let _: () = msg_send![&*layer, setBackgroundColor: &*bg];
            }
        }

        let detail = FlippedView::new(
            mtm,
            CGRect::new(
                CGPoint::new(SIDEBAR_W, 0.0),
                CGSize::new(WIN_W - SIDEBAR_W, WIN_H),
            ),
        );

        root.addSubview(&sidebar);
        root.addSubview(&detail);
        window.setContentView(Some(&root));

        let hub = SettingsActionHub::new(mtm);
        let active_tab = Rc::new(RefCell::new(0usize));
        let recording_shortcut: Rc<RefCell<Option<ShortcutField>>> = Rc::new(RefCell::new(None));
        let on_action_rc: Rc<Box<dyn Fn(AppAction)>> = Rc::new(Box::new(on_action));
        let on_tab_change: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));

        // Local keyDown monitor for interactive shortcut recording when Settings is focused
        let rec_ref = Rc::clone(&recording_shortcut);
        let act_ref = Rc::clone(&on_action_rc);
        let win_num = window.windowNumber();
        let key_block = block2::RcBlock::new(move |ev: std::ptr::NonNull<NSEvent>| -> *mut NSEvent {
            let e = unsafe { ev.as_ref() };
            if e.windowNumber() != win_num {
                return ev.as_ptr();
            }
            let Some(field) = *rec_ref.borrow() else {
                return ev.as_ptr();
            };
            if e.keyCode() == 53 {
                // Esc cancels recording
                *rec_ref.borrow_mut() = None;
                return std::ptr::null_mut();
            }
            if let Some(accel) = event_to_accelerator(e) {
                *rec_ref.borrow_mut() = None;
                act_ref(AppAction::SetShortcut(field, accel));
                return std::ptr::null_mut();
            }
            std::ptr::null_mut()
        });
        let key_monitor = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &key_block)
        };

        Self {
            mtm,
            window,
            sidebar_view: sidebar,
            detail_view: detail,
            hub,
            active_tab,
            recording_shortcut,
            on_action: on_action_rc,
            on_tab_change,
            _key_monitor: RefCell::new(key_monitor),
        }
    }

    pub fn set_rebuild_callback(&self, cb: impl Fn() + 'static) {
        *self.on_tab_change.borrow_mut() = Some(Rc::new(cb));
    }

    pub fn open(&self, state: &AppState) {
        let screen = selected_screen_frame(self.mtm, state.prefs.selected_monitor);
        let centered = CGRect::new(
            CGPoint::new(
                screen.origin.x + (screen.size.width - WIN_W) / 2.0,
                screen.origin.y + (screen.size.height - WIN_H) / 2.0,
            ),
            CGSize::new(WIN_W, WIN_H),
        );
        self.window.setFrame_display(centered, true);
        self.rebuild(state);
        self.window.makeKeyAndOrderFront(None);
        let app = objc2_app_kit::NSApplication::sharedApplication(self.mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }

    pub fn close(&self) {
        *self.recording_shortcut.borrow_mut() = None;
        self.window.orderOut(None);
    }

    pub fn is_visible(&self) -> bool {
        self.window.isVisible()
    }

    /// True while a text field has the cursor (its field editor is the first responder).
    pub fn is_editing_text(&self) -> bool {
        self.is_visible()
            && self.window.firstResponder().is_some_and(|r| unsafe {
                msg_send![&*r, isKindOfClass: objc2::class!(NSText)]
            })
    }

    pub fn is_permissions_tab_active(&self) -> bool {
        self.is_visible() && *self.active_tab.borrow() == 5
    }

    pub fn rebuild(&self, state: &AppState) {
        clear_subviews(&self.sidebar_view);
        clear_subviews(&self.detail_view);
        self.hub.clear();

        let l = UiLang::resolve(&state.prefs.ui_lang);
        self.window
            .setTitle(&NSString::from_str(tr(l, "Scripter 설정", "Scripter 設定", "Scripter Settings")));

        let current_tab = (*self.active_tab.borrow()).min(6);

        // Sidebar title + tabs
        let title = make_label(self.mtm, tr(l, "카테고리", "カテゴリ", "Categories"), 11.5, true, true);
        title.setFrame(CGRect::new(CGPoint::new(16.0, 16.0), CGSize::new(158.0, 18.0)));
        self.sidebar_view.addSubview(&title);

        for (idx, name) in tab_titles(l).iter().enumerate() {
            let btn = make_push_button(self.mtm, name);
            btn.setFrame(CGRect::new(
                CGPoint::new(12.0, 42.0 + idx as f64 * 36.0),
                CGSize::new(SIDEBAR_W - 24.0, 30.0),
            ));
            if idx == current_tab {
                btn.setContentTintColor(Some(&NSColor::controlAccentColor()));
                btn.setState(NSControlStateValueOn);
            }
            let tab_rc = Rc::clone(&self.active_tab);
            let rec_rc = Rc::clone(&self.recording_shortcut);
            let rebuild_rc = Rc::clone(&self.on_tab_change);
            self.hub.bind(&btn, move |_| {
                *tab_rc.borrow_mut() = idx;
                *rec_rc.borrow_mut() = None;
                let cb = rebuild_rc.borrow().clone();
                if let Some(cb) = cb {
                    cb();
                }
            });
            self.sidebar_view.addSubview(&btn);
        }

        // Right detail pane
        match current_tab {
            0 => self.build_tab_general(state, l),
            1 => self.build_tab_speech(state, l),
            2 => self.build_tab_ocr(state, l),
            3 => self.build_tab_record(state, l),
            4 => self.build_tab_shortcuts(state, l),
            5 => self.build_tab_permissions(l),
            _ => self.build_tab_reset(l),
        }
    }

    fn build_tab_general(&self, st: &AppState, l: UiLang) {
        self.add_heading(tr(l, "일반", "一般", "General"), 16.0);

        // 0. App UI Language selector
        self.add_field_label(tr(l, "앱 언어 (메뉴 · 설정)", "アプリ言語 (メニュー・設定)", "App Language (Menus & Settings)"), 48.0);
        let ui_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 68.0), CGSize::new(450.0, 28.0)),
            false,
        );
        let ui_codes = ["system", "ko", "ja", "en"];
        let sys_lbl = system_ui_lang_option_label(l);
        ui_pop.addItemWithTitle(&NSString::from_str(&sys_lbl));
        ui_pop.addItemWithTitle(&NSString::from_str("한국어"));
        ui_pop.addItemWithTitle(&NSString::from_str("日本語"));
        ui_pop.addItemWithTitle(&NSString::from_str("English"));
        let ui_sel = ui_codes
            .iter()
            .position(|c| *c == st.prefs.ui_lang)
            .unwrap_or(0);
        ui_pop.selectItemAtIndex(ui_sel as isize);
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&ui_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(code) = ui_codes.get(idx as usize)
            {
                act(AppAction::SetUiLang((*code).to_owned()));
            }
        });
        self.detail_view.addSubview(&ui_pop);

        // 1. Audio source mode (Loopback / Both / Mic)
        self.add_field_label(tr(l, "오디오 입력 소스", "オーディオ入力ソース", "Audio Input Source"), 106.0);
        let src_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 126.0), CGSize::new(450.0, 28.0)),
            false,
        );
        let src_modes = ["loopback", "both", "mic"];
        for code in src_modes {
            src_pop.addItemWithTitle(&NSString::from_str(audio_source_long_label(l, code)));
        }
        let src_sel = src_modes
            .iter()
            .position(|code| *code == st.prefs.audio_source)
            .unwrap_or(0);
        src_pop.selectItemAtIndex(src_sel as isize);
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&src_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(code) = src_modes.get(idx as usize)
            {
                act(AppAction::SetAudioSource((*code).to_owned()));
            }
        });
        self.detail_view.addSubview(&src_pop);

        // 2. Loopback device selector
        self.add_field_label(tr(l, "루프백 장비", "ループバック機器", "Loopback Device"), 164.0);
        let lb_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 184.0), CGSize::new(450.0, 28.0)),
            false,
        );
        let mut lb_ids: Vec<String> = Vec::new();
        for dev in &st.loopback_devices {
            lb_ids.push(dev.id.clone());
            let disp = loopback_device_display(l, &dev.id, &dev.label);
            lb_pop.addItemWithTitle(&NSString::from_str(&disp));
        }
        if lb_ids.is_empty() {
            lb_ids.push("system".to_owned());
            lb_pop.addItemWithTitle(&NSString::from_str(&loopback_device_display(l, "system", "")));
        }
        let lb_sel = lb_ids
            .iter()
            .position(|id| *id == st.prefs.loopback_device)
            .unwrap_or(0);
        lb_pop.selectItemAtIndex(lb_sel as isize);
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&lb_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(id) = lb_ids.get(idx as usize)
            {
                act(AppAction::SetLoopbackDevice(id.clone()));
            }
        });
        self.detail_view.addSubview(&lb_pop);

        // 3. Microphone popup
        self.add_field_label(tr(l, "마이크 장치", "マイク機器", "Microphone"), 222.0);
        let mic_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 242.0), CGSize::new(450.0, 28.0)),
            false,
        );
        let mut mic_ids = vec![String::new()];
        mic_pop.addItemWithTitle(&NSString::from_str(tr(l, "기본 마이크", "デフォルトマイク", "Default Microphone")));
        for m in &st.mics {
            mic_ids.push(m.clone());
            mic_pop.addItemWithTitle(&NSString::from_str(m));
        }
        let sel_idx = mic_ids
            .iter()
            .position(|id| *id == st.prefs.mic_name)
            .unwrap_or(0);
        mic_pop.selectItemAtIndex(sel_idx as isize);
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&mic_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(id) = mic_ids.get(idx as usize)
            {
                act(AppAction::SetMic(id.clone()));
            }
        });
        self.detail_view.addSubview(&mic_pop);

        let refresh = make_push_button(self.mtm, tr(l, "장치 · 모델 새로고침", "機器・モデルを更新", "Refresh Devices & Models"));
        refresh.setFrame(CGRect::new(CGPoint::new(24.0, 288.0), CGSize::new(190.0, 30.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&refresh, move |_| act(AppAction::RefreshModels));
        self.detail_view.addSubview(&refresh);
    }

    fn build_tab_speech(&self, st: &AppState, l: UiLang) {
        let pane_w = WIN_W - SIDEBAR_W;
        let doc_h = 980.0;

        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(self.mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w, WIN_H)),
        );
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);

        // `page` stacks three blocks: models, speech detection, and the caption design sections.
        let models_h = 186.0;
        let detect_h = 192.0;
        let doc_y = models_h + detect_h;
        let page = FlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w - 16.0, doc_y + doc_h)),
        );
        self.add_models_section(&page, st, l);
        let detect = FlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(0.0, models_h), CGSize::new(pane_w - 16.0, detect_h)),
        );
        self.add_speech_detection_section(&detect, st, l);
        page.addSubview(&detect);

        let doc = FlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(0.0, doc_y), CGSize::new(pane_w - 16.0, doc_h)),
        );
        page.addSubview(&doc);

        let add_section = |title: &str, y: f64| {
            let lbl = make_label(self.mtm, title, 15.5, true, false);
            lbl.setFrame(CGRect::new(CGPoint::new(24.0, y), CGSize::new(480.0, 22.0)));
            doc.addSubview(&lbl);
        };
        let add_lbl = |title: &str, y: f64| {
            let lbl = make_label(self.mtm, title, 12.5, true, false);
            lbl.setFrame(CGRect::new(CGPoint::new(24.0, y), CGSize::new(400.0, 18.0)));
            doc.addSubview(&lbl);
        };

        // --- Section 1: 배경 · 투명도 ---
        add_section(tr(l, "배경 · 투명도", "背景・透明度", "Background & Opacity"), 18.0);
        add_lbl(tr(l, "배경 색상", "背景色", "Background Color"), 50.0);
        let well = NSColorWell::initWithFrame(
            NSColorWell::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 72.0), CGSize::new(60.0, 28.0)),
        );
        well.setColor(&ns_color_hex(&st.prefs.bg_color, 1.0));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&well, move |sender| {
            let color: Retained<NSColor> = unsafe { msg_send![sender, color] };
            act(AppAction::SetBgColor(hex_from_ns_color(&color)));
        });
        doc.addSubview(&well);

        for (i, (_, hex)) in BG_PRESETS.iter().enumerate() {
            let btn = make_push_button(self.mtm, bg_preset_label(l, hex));
            btn.setFrame(CGRect::new(
                CGPoint::new(96.0 + i as f64 * 104.0, 72.0),
                CGSize::new(96.0, 28.0),
            ));
            let act = Rc::clone(&self.on_action);
            let h = (*hex).to_owned();
            self.hub.bind(&btn, move |_| act(AppAction::SetBgColor(h.clone())));
            doc.addSubview(&btn);
        }

        let fl_prefix = tr(l, "플로팅 배경 불투명도", "フローティング背景の不透明度", "Floating Background Opacity");
        let fl_lbl = make_label(
            self.mtm,
            &format!("{fl_prefix}: {}%", st.prefs.floating_opacity),
            12.5,
            true,
            false,
        );
        fl_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 114.0), CGSize::new(360.0, 18.0)));
        doc.addSubview(&fl_lbl);

        let fl_slider = make_slider(self.mtm, 0.0, 100.0, f64::from(st.prefs.floating_opacity));
        fl_slider.setFrame(CGRect::new(CGPoint::new(24.0, 136.0), CGSize::new(420.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let fl_lbl_c = fl_lbl.clone();
        self.hub.bind(&fl_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let pct = v.round().clamp(0.0, 100.0) as u8;
            fl_lbl_c.setStringValue(&NSString::from_str(&format!("{fl_prefix}: {pct}%")));
            act(AppAction::SetFloatingOpacity(pct));
        });
        doc.addSubview(&fl_slider);

        let cap_prefix = tr(l, "자막 배경 불투명도", "字幕背景の不透明度", "Caption Box Opacity");
        let cap_lbl = make_label(
            self.mtm,
            &format!("{cap_prefix}: {}%", st.prefs.caption_opacity),
            12.5,
            true,
            false,
        );
        cap_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 170.0), CGSize::new(360.0, 18.0)));
        doc.addSubview(&cap_lbl);

        let cap_slider = make_slider(self.mtm, 0.0, 100.0, f64::from(st.prefs.caption_opacity));
        cap_slider.setFrame(CGRect::new(CGPoint::new(24.0, 192.0), CGSize::new(420.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let cap_lbl_c = cap_lbl.clone();
        self.hub.bind(&cap_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let pct = v.round().clamp(0.0, 100.0) as u8;
            cap_lbl_c.setStringValue(&NSString::from_str(&format!("{cap_prefix}: {pct}%")));
            act(AppAction::SetCaptionOpacity(pct));
        });
        doc.addSubview(&cap_slider);

        // --- Section 2: 음성인식 자막 (원문) ---
        add_section(tr(l, "음성인식 자막 (원문)", "音声認識字幕 (原文)", "Speech Captions (Source)"), 240.0);
        add_lbl(tr(l, "글씨 폰트", "フォント", "Font"), 272.0);
        let src_font_pop = make_font_popup(self.mtm, &st.prefs.src_font);
        src_font_pop.setFrame(CGRect::new(CGPoint::new(24.0, 294.0), CGSize::new(380.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&src_font_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some((id, _)) = FONT_CHOICES.get(idx as usize)
            {
                act(AppAction::SetSrcFont((*id).to_owned()));
            }
        });
        doc.addSubview(&src_font_pop);

        let sz_prefix = tr(l, "글자 크기", "文字サイズ", "Font Size");
        let src_sz_lbl = make_label(
            self.mtm,
            &format!("{sz_prefix}: {} pt", st.prefs.src_size),
            12.5,
            true,
            false,
        );
        src_sz_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 334.0), CGSize::new(220.0, 18.0)));
        doc.addSubview(&src_sz_lbl);

        let src_sz_slider = make_slider(self.mtm, 14.0, 72.0, f64::from(st.prefs.src_size));
        src_sz_slider.setFrame(CGRect::new(CGPoint::new(24.0, 356.0), CGSize::new(320.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let lbl_c = src_sz_lbl.clone();
        self.hub.bind(&src_sz_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let px = v.round().clamp(14.0, 72.0) as u16;
            lbl_c.setStringValue(&NSString::from_str(&format!("{sz_prefix}: {px} pt")));
            act(AppAction::SetSrcSize(px));
        });
        doc.addSubview(&src_sz_slider);

        let src_col_lbl = make_label(self.mtm, tr(l, "글자 색상", "文字色", "Text Color"), 12.5, true, false);
        src_col_lbl.setFrame(CGRect::new(CGPoint::new(370.0, 334.0), CGSize::new(110.0, 18.0)));
        doc.addSubview(&src_col_lbl);

        let src_well = NSColorWell::initWithFrame(
            NSColorWell::alloc(self.mtm),
            CGRect::new(CGPoint::new(370.0, 354.0), CGSize::new(60.0, 28.0)),
        );
        src_well.setColor(&ns_color_hex(&st.prefs.src_color, 1.0));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&src_well, move |sender| {
            let color: Retained<NSColor> = unsafe { msg_send![sender, color] };
            act(AppAction::SetSrcColor(hex_from_ns_color(&color)));
        });
        doc.addSubview(&src_well);

        let src_line_prefix = tr(l, "음성인식 자막 최대 줄 수", "音声認識字幕の最大行数", "Speech Caption Max Lines");
        let line_unit = tr(l, "줄", "行", " lines");
        let src_line_lbl = make_label(
            self.mtm,
            &format!("{src_line_prefix}: {}{line_unit}", st.prefs.src_max_lines),
            12.5,
            true,
            false,
        );
        src_line_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 394.0), CGSize::new(340.0, 18.0)));
        doc.addSubview(&src_line_lbl);

        let src_line_slider = make_slider(self.mtm, 1.0, 6.0, f64::from(st.prefs.src_max_lines));
        src_line_slider.setFrame(CGRect::new(CGPoint::new(24.0, 416.0), CGSize::new(260.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let sll = src_line_lbl.clone();
        self.hub.bind(&src_line_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let n = v.round().clamp(1.0, 6.0) as u8;
            sll.setStringValue(&NSString::from_str(&format!("{src_line_prefix}: {n}{line_unit}")));
            act(AppAction::SetSrcMaxLines(n));
        });
        doc.addSubview(&src_line_slider);

        // --- Section 3: 번역 자막 ---
        add_section(tr(l, "번역 자막", "翻訳字幕", "Translation Captions"), 468.0);
        let tr_chk = make_checkbox(
            self.mtm,
            tr(l, "실시간 번역 켜기", "リアルタイム翻訳を有効にする", "Enable Real-time Translation"),
            st.prefs.translate_enabled,
        );
        tr_chk.setFrame(CGRect::new(CGPoint::new(24.0, 500.0), CGSize::new(280.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&tr_chk, move |_| act(AppAction::ToggleTranslate));
        doc.addSubview(&tr_chk);

        add_lbl(tr(l, "번역 글씨 폰트", "翻訳フォント", "Translation Font"), 536.0);
        let dst_font_pop = make_font_popup(self.mtm, &st.prefs.dst_font);
        dst_font_pop.setFrame(CGRect::new(CGPoint::new(24.0, 558.0), CGSize::new(380.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&dst_font_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some((id, _)) = FONT_CHOICES.get(idx as usize)
            {
                act(AppAction::SetDstFont((*id).to_owned()));
            }
        });
        doc.addSubview(&dst_font_pop);

        let dst_sz_prefix = tr(l, "번역 글자 크기", "翻訳文字サイズ", "Translation Font Size");
        let dst_sz_lbl = make_label(
            self.mtm,
            &format!("{dst_sz_prefix}: {} pt", st.prefs.dst_size),
            12.5,
            true,
            false,
        );
        dst_sz_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 598.0), CGSize::new(220.0, 18.0)));
        doc.addSubview(&dst_sz_lbl);

        let dst_sz_slider = make_slider(self.mtm, 12.0, 64.0, f64::from(st.prefs.dst_size));
        dst_sz_slider.setFrame(CGRect::new(CGPoint::new(24.0, 620.0), CGSize::new(320.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let dlbl = dst_sz_lbl.clone();
        self.hub.bind(&dst_sz_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let px = v.round().clamp(12.0, 64.0) as u16;
            dlbl.setStringValue(&NSString::from_str(&format!("{dst_sz_prefix}: {px} pt")));
            act(AppAction::SetDstSize(px));
        });
        doc.addSubview(&dst_sz_slider);

        let dst_col_lbl = make_label(self.mtm, tr(l, "번역 글자 색상", "翻訳文字色", "Translation Color"), 12.5, true, false);
        dst_col_lbl.setFrame(CGRect::new(CGPoint::new(370.0, 598.0), CGSize::new(130.0, 18.0)));
        doc.addSubview(&dst_col_lbl);

        let dst_well = NSColorWell::initWithFrame(
            NSColorWell::alloc(self.mtm),
            CGRect::new(CGPoint::new(370.0, 618.0), CGSize::new(60.0, 28.0)),
        );
        dst_well.setColor(&ns_color_hex(&st.prefs.dst_color, 1.0));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&dst_well, move |sender| {
            let color: Retained<NSColor> = unsafe { msg_send![sender, color] };
            act(AppAction::SetDstColor(hex_from_ns_color(&color)));
        });
        doc.addSubview(&dst_well);

        let dst_line_prefix = tr(l, "번역 자막 최대 줄 수", "翻訳字幕の最大行数", "Translation Max Lines");
        let dst_line_lbl = make_label(
            self.mtm,
            &format!("{dst_line_prefix}: {}{line_unit}", st.prefs.dst_max_lines),
            12.5,
            true,
            false,
        );
        dst_line_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 658.0), CGSize::new(340.0, 18.0)));
        doc.addSubview(&dst_line_lbl);

        let dst_line_slider = make_slider(self.mtm, 1.0, 6.0, f64::from(st.prefs.dst_max_lines));
        dst_line_slider.setFrame(CGRect::new(CGPoint::new(24.0, 680.0), CGSize::new(260.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let dll = dst_line_lbl.clone();
        self.hub.bind(&dst_line_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let n = v.round().clamp(1.0, 6.0) as u8;
            dll.setStringValue(&NSString::from_str(&format!("{dst_line_prefix}: {n}{line_unit}")));
            act(AppAction::SetDstMaxLines(n));
        });
        doc.addSubview(&dst_line_slider);

        // --- Section 4: 자막 영역 테두리 ---
        add_section(
            tr(l, "자막 영역 테두리", "字幕エリアの枠", "Caption Area Border"),
            734.0,
        );
        let hide_cb_chk = make_checkbox(
            self.mtm,
            tr(
                l,
                "자막 영역 테두리 표시 안하기",
                "字幕エリアの枠を表示しない",
                "Hide caption area border",
            ),
            !st.prefs.caption_border_enabled,
        );
        hide_cb_chk.setFrame(CGRect::new(CGPoint::new(24.0, 766.0), CGSize::new(340.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&hide_cb_chk, move |_| act(AppAction::ToggleCaptionBorder));
        doc.addSubview(&hide_cb_chk);

        let cb_op_prefix = tr(l, "자막 영역 테두리 불투명도", "字幕枠の不透明度", "Caption Border Opacity");
        let cb_op_lbl = make_label(
            self.mtm,
            &format!("{cb_op_prefix}: {}%", st.prefs.caption_border_opacity),
            12.5,
            true,
            false,
        );
        cb_op_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 800.0), CGSize::new(260.0, 18.0)));
        doc.addSubview(&cb_op_lbl);

        let cb_op_slider = make_slider(self.mtm, 0.0, 100.0, f64::from(st.prefs.caption_border_opacity));
        cb_op_slider.setFrame(CGRect::new(CGPoint::new(24.0, 822.0), CGSize::new(320.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let cb_op_lbl_c = cb_op_lbl.clone();
        self.hub.bind(&cb_op_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let pct = v.round().clamp(0.0, 100.0) as u8;
            cb_op_lbl_c.setStringValue(&NSString::from_str(&format!("{cb_op_prefix}: {pct}%")));
            act(AppAction::SetCaptionBorderOpacity(pct));
        });
        doc.addSubview(&cb_op_slider);

        let cb_col_lbl = make_label(
            self.mtm,
            tr(l, "테두리 색상", "枠の色", "Border Color"),
            12.5,
            true,
            false,
        );
        cb_col_lbl.setFrame(CGRect::new(CGPoint::new(370.0, 800.0), CGSize::new(110.0, 18.0)));
        doc.addSubview(&cb_col_lbl);

        let cb_col_well = NSColorWell::initWithFrame(
            NSColorWell::alloc(self.mtm),
            CGRect::new(CGPoint::new(370.0, 820.0), CGSize::new(60.0, 28.0)),
        );
        cb_col_well.setColor(&ns_color_hex(&st.prefs.caption_border_color, 1.0));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&cb_col_well, move |sender| {
            let color: Retained<NSColor> = unsafe { msg_send![sender, color] };
            act(AppAction::SetCaptionBorderColor(hex_from_ns_color(&color)));
        });
        doc.addSubview(&cb_col_well);

        scroll.setDocumentView(Some(&page));
        self.detail_view.addSubview(&scroll);
    }

    fn make_monitor_popup(
        &self,
        st: &AppState,
        l: UiLang,
        selected: usize,
        action: fn(usize) -> AppAction,
    ) -> Retained<NSPopUpButton> {
        let pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(450.0, 28.0)),
            false,
        );
        let mut ids: Vec<usize> = Vec::new();
        for m in &st.monitors {
            ids.push(m.idx);
            pop.addItemWithTitle(&NSString::from_str(&m.label));
        }
        if ids.is_empty() {
            ids.push(0);
            pop.addItemWithTitle(&NSString::from_str(tr(l, "기본 모니터", "メインモニター", "Main Display")));
        }
        pop.selectItemAtIndex(ids.iter().position(|id| *id == selected).unwrap_or(0) as isize);
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if let Some(id) = usize::try_from(idx).ok().and_then(|i| ids.get(i)) {
                act(action(*id));
            }
        });
        pop
    }

    fn add_models_section(&self, page: &FlippedView, st: &AppState, l: UiLang) {
        let title = make_label(self.mtm, tr(l, "모델", "モデル", "Models"), 15.5, true, false);
        title.setFrame(CGRect::new(CGPoint::new(24.0, 18.0), CGSize::new(480.0, 22.0)));
        page.addSubview(&title);
        let field_label = |text: &str, y: f64| {
            let lbl = make_label(self.mtm, text, 12.5, true, false);
            lbl.setFrame(CGRect::new(CGPoint::new(24.0, y), CGSize::new(400.0, 18.0)));
            page.addSubview(&lbl);
        };

        // STT model popup
        field_label(tr(l, "음성인식 모델", "音声認識モデル", "Speech Recognition Model"), 50.0);
        let stt_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 70.0), CGSize::new(450.0, 28.0)),
            false,
        );
        let mut stt_ids = vec!["auto".to_owned()];
        stt_pop.addItemWithTitle(&NSString::from_str(tr(
            l,
            "자동 (영어 → Parakeet-TDT-0.6B-v2 / 그 외 → Whisper)",
            "自動 (英語 → Parakeet-TDT-0.6B-v2 / その他 → Whisper)",
            "Auto (English → Parakeet-TDT-0.6B-v2 / Others → Whisper)",
        )));
        for opt in &st.stt_models {
            stt_ids.push(opt.id.clone());
            stt_pop.addItemWithTitle(&NSString::from_str(&opt.label));
        }
        let stt_sel = stt_ids
            .iter()
            .position(|id| *id == st.prefs.stt_model)
            .unwrap_or(0);
        stt_pop.selectItemAtIndex(stt_sel as isize);
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&stt_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(id) = stt_ids.get(idx as usize)
            {
                act(AppAction::SetSttModel(id.clone()));
            }
        });
        page.addSubview(&stt_pop);

        let hint = make_label(
            self.mtm,
            tr(
                l,
                "자동 모드: 언어가 영어일 때 Parakeet-TDT-0.6B-v2(MLX), 한국어·일본어·자동일 때 Whisper 사용",
                "自動モード: 英語選択時は Parakeet-TDT-0.6B-v2(MLX)、その他は Whisper を自動使用",
                "Auto: uses Parakeet-TDT-0.6B-v2 (MLX) for English and Whisper Metal for all other languages",
            ),
            11.2,
            false,
            true,
        );
        hint.setFrame(CGRect::new(CGPoint::new(24.0, 102.0), CGSize::new(535.0, 18.0)));
        page.addSubview(&hint);

        // LLM translation model popup
        field_label(tr(l, "번역 모델 (로컬 MLX 직접 호출)", "翻訳モデル (ローカルMLX直接実行)", "Translation Model (Direct Local MLX)"), 130.0);
        let llm_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 150.0), CGSize::new(450.0, 28.0)),
            false,
        );
        let mut llm_ids: Vec<String> = Vec::new();
        if st.llm_models.is_empty() {
            llm_pop.addItemWithTitle(&NSString::from_str(tr(l, "(로컬 MLX 모델 없음)", "(ローカルMLXモデルなし)", "(No local MLX models)")));
            llm_ids.push(String::new());
        } else {
            for m in &st.llm_models {
                llm_ids.push(m.clone());
                llm_pop.addItemWithTitle(&NSString::from_str(m));
            }
        }
        let llm_sel = llm_ids
            .iter()
            .position(|id| *id == st.prefs.llm_model)
            .unwrap_or(0);
        llm_pop.selectItemAtIndex(llm_sel as isize);
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&llm_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(id) = llm_ids.get(idx as usize)
                && !id.is_empty()
            {
                act(AppAction::SetLlmModel(id.clone()));
            }
        });
        page.addSubview(&llm_pop);
    }

    fn add_speech_detection_section(&self, page: &FlippedView, st: &AppState, l: UiLang) {
        let title = make_label(self.mtm, tr(l, "음성 감지", "音声検出", "Speech Detection"), 15.5, true, false);
        title.setFrame(CGRect::new(CGPoint::new(24.0, 18.0), CGSize::new(480.0, 22.0)));
        page.addSubview(&title);

        let prefix = tr(l, "음성 감지 기준", "音声検出のしきい値", "Detection Threshold");
        let default_mark = tr(l, "기본값", "標準", "default");
        let describe = move |v: u8| {
            if v == VAD_THRESHOLD_DEFAULT {
                format!("{prefix}: {v} ({default_mark})")
            } else {
                format!("{prefix}: {v}")
            }
        };
        let lbl = make_label(self.mtm, &describe(st.prefs.vad_threshold), 12.5, true, false);
        lbl.setFrame(CGRect::new(CGPoint::new(24.0, 50.0), CGSize::new(360.0, 18.0)));
        page.addSubview(&lbl);

        let (min, max) = (f64::from(VAD_THRESHOLD_MIN), f64::from(VAD_THRESHOLD_MAX));
        let slider = make_slider(self.mtm, min, max, f64::from(st.prefs.vad_threshold));
        slider.setFrame(CGRect::new(CGPoint::new(24.0, 72.0), CGSize::new(420.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let lbl_c = lbl.clone();
        self.hub.bind(&slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let v = v.round().clamp(min, max) as u8;
            lbl_c.setStringValue(&NSString::from_str(&describe(v)));
            act(AppAction::SetVadThreshold(v));
        });
        page.addSubview(&slider);

        let hint = make_label(
            self.mtm,
            tr(
                l,
                "낮추면 작은 소리와 짧은 대답도 인식하고, 높이면 잡음을 더 무시합니다.",
                "下げると小さな声や短い返事も認識し、上げると雑音をより無視します。",
                "Lower picks up quiet speech and short replies; higher ignores more noise.",
            ),
            11.2,
            false,
            true,
        );
        hint.setFrame(CGRect::new(CGPoint::new(24.0, 98.0), CGSize::new(520.0, 18.0)));
        page.addSubview(&hint);

        let mon_lbl = make_label(
            self.mtm,
            tr(
                l,
                "자막 표시 모니터 (투명 플로팅 모드)",
                "字幕の表示モニター（透明フローティング）",
                "Caption Display (Transparent Floating)",
            ),
            12.5,
            true,
            false,
        );
        mon_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 130.0), CGSize::new(400.0, 18.0)));
        page.addSubview(&mon_lbl);
        let mon_pop = self.make_monitor_popup(st, l, st.prefs.selected_monitor, AppAction::SetMonitor);
        mon_pop.setFrame(CGRect::new(CGPoint::new(24.0, 152.0), CGSize::new(450.0, 28.0)));
        page.addSubview(&mon_pop);
    }

    fn build_tab_ocr(&self, st: &AppState, l: UiLang) {
        let pane_w = WIN_W - SIDEBAR_W;
        let doc_h = 990.0;
        let ocr = &st.prefs.ocr;

        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(self.mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w, WIN_H)),
        );
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);

        let doc = FlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w - 16.0, doc_h)),
        );

        let add_section = |title: &str, y: f64| {
            let lbl = make_label(self.mtm, title, 15.5, true, false);
            lbl.setFrame(CGRect::new(CGPoint::new(24.0, y), CGSize::new(480.0, 22.0)));
            doc.addSubview(&lbl);
        };
        let add_lbl = |title: &str, y: f64| {
            let lbl = make_label(self.mtm, title, 12.5, true, false);
            lbl.setFrame(CGRect::new(CGPoint::new(24.0, y), CGSize::new(420.0, 18.0)));
            doc.addSubview(&lbl);
        };

        // --- Section 1: 화면 영역 OCR 번역 ---
        add_section(
            tr(l, "화면 영역 OCR 실시간 번역", "画面領域OCRリアルタイム翻訳", "Screen Region OCR Translation"),
            18.0,
        );

        let en_chk = make_checkbox(
            self.mtm,
            tr(l, "화면 OCR 번역 켜기", "画面OCR翻訳を有効にする", "Enable Screen OCR Translation"),
            ocr.enabled,
        );
        en_chk.setFrame(CGRect::new(CGPoint::new(24.0, 48.0), CGSize::new(320.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&en_chk, move |_| act(AppAction::ToggleOcr));
        doc.addSubview(&en_chk);

        // Sensitivity slider
        let sens_prefix = tr(l, "OCR 감지도", "OCR検知感度", "OCR Sensitivity");
        let default_mark = tr(l, "기본값", "標準", "default");
        let describe_sens = move |v: u8| {
            if v == OCR_SENSITIVITY_DEFAULT {
                format!("{sens_prefix}: {v} ({default_mark})")
            } else {
                format!("{sens_prefix}: {v}")
            }
        };
        let sens_lbl = make_label(self.mtm, &describe_sens(ocr.sensitivity), 12.5, true, false);
        sens_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 80.0), CGSize::new(360.0, 18.0)));
        doc.addSubview(&sens_lbl);

        let sens_slider = make_slider(self.mtm, 0.0, f64::from(OCR_SENSITIVITY_MAX), f64::from(ocr.sensitivity));
        sens_slider.setFrame(CGRect::new(CGPoint::new(24.0, 100.0), CGSize::new(420.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let sens_lbl_c = sens_lbl.clone();
        self.hub.bind(&sens_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let v = v.round().clamp(0.0, f64::from(OCR_SENSITIVITY_MAX)) as u8;
            sens_lbl_c.setStringValue(&NSString::from_str(&describe_sens(v)));
            act(AppAction::SetOcrSensitivity(v));
        });
        doc.addSubview(&sens_slider);

        let sens_hint = make_label(
            self.mtm,
            tr(
                l,
                "100보다 높이면 더 빠르게, 숫자·짧은 글자까지 인식합니다. 낮추면 전력을 아낍니다.",
                "100より上げるとより速く、数字や短い文字も認識します。下げると省電力になります。",
                "Above 100: faster, and includes numbers and very short text. Lower saves power.",
            ),
            11.2,
            false,
            true,
        );
        sens_hint.setFrame(CGRect::new(CGPoint::new(24.0, 124.0), CGSize::new(520.0, 18.0)));
        doc.addSubview(&sens_hint);

        // --- Section 2: 멀티모니터 · 언어 ---
        add_section(
            tr(l, "모니터 · 언어 설정", "モニター・言語設定", "Displays & Languages"),
            150.0,
        );

        // Capture monitor
        add_lbl(tr(l, "캡쳐 영역 모니터", "キャプチャ対象モニター", "Capture Display"), 180.0);
        let cap_mon_pop =
            self.make_monitor_popup(st, l, ocr.capture_monitor, AppAction::SetOcrCaptureMonitor);
        cap_mon_pop.setFrame(CGRect::new(CGPoint::new(24.0, 202.0), CGSize::new(450.0, 28.0)));
        doc.addSubview(&cap_mon_pop);

        // Display monitor (independent from capture monitor!)
        add_lbl(
            tr(l, "번역 표시 모니터 (다른 모니터 지정 가능)", "翻訳表示モニター（別モニター指定可）", "Translation Display (Independent Monitor)"),
            240.0,
        );
        let disp_mon_pop =
            self.make_monitor_popup(st, l, ocr.display_monitor, AppAction::SetOcrDisplayMonitor);
        disp_mon_pop.setFrame(CGRect::new(CGPoint::new(24.0, 262.0), CGSize::new(450.0, 28.0)));
        doc.addSubview(&disp_mon_pop);

        // OCR language & Target language side by side
        let ocr_lang_lbl = make_label(
            self.mtm,
            tr(l, "OCR 인식 언어", "OCR認識言語", "OCR Source Language"),
            12.5,
            true,
            false,
        );
        ocr_lang_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 300.0), CGSize::new(210.0, 18.0)));
        doc.addSubview(&ocr_lang_lbl);

        let ocr_lang_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 322.0), CGSize::new(215.0, 28.0)),
            false,
        );
        let ocr_langs = ["auto", "en", "ja", "ko"];
        for code in ocr_langs {
            ocr_lang_pop.addItemWithTitle(&NSString::from_str(stt_lang_label(l, code)));
        }
        let ol_sel = ocr_langs.iter().position(|c| *c == ocr.ocr_lang).unwrap_or(0);
        ocr_lang_pop.selectItemAtIndex(ol_sel as isize);
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&ocr_lang_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(code) = ocr_langs.get(idx as usize)
            {
                act(AppAction::SetOcrLang((*code).to_owned()));
            }
        });
        doc.addSubview(&ocr_lang_pop);

        let dst_lang_lbl = make_label(
            self.mtm,
            tr(l, "OCR 번역 언어", "OCR翻訳先言語", "OCR Target Language"),
            12.5,
            true,
            false,
        );
        dst_lang_lbl.setFrame(CGRect::new(CGPoint::new(258.0, 300.0), CGSize::new(210.0, 18.0)));
        doc.addSubview(&dst_lang_lbl);

        let dst_lang_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(258.0, 322.0), CGSize::new(215.0, 28.0)),
            false,
        );
        let dst_langs = ["auto", "ko", "ja", "en"];
        for code in dst_langs {
            dst_lang_pop.addItemWithTitle(&NSString::from_str(target_lang_label(l, code)));
        }
        let dl_sel = dst_langs.iter().position(|c| *c == ocr.target_lang).unwrap_or(1);
        dst_lang_pop.selectItemAtIndex(dl_sel as isize);
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&dst_lang_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(code) = dst_langs.get(idx as usize)
            {
                act(AppAction::SetOcrTargetLang((*code).to_owned()));
            }
        });
        doc.addSubview(&dst_lang_pop);

        // --- Section 3: 표시 옵션 및 영역 편집 ---
        add_section(
            tr(l, "표시 옵션 · 영역 편집", "表示オプション・領域編集", "Display Options & Regions"),
            370.0,
        );

        let show_src_chk = make_checkbox(
            self.mtm,
            tr(
                l,
                "원문도 함께 표시 (체크 해제 시 번역문만 표시)",
                "原文も一緒に表示（オフで翻訳文のみ表示）",
                "Also show OCR source text (unchecked = translation only)",
            ),
            ocr.show_source,
        );
        show_src_chk.setFrame(CGRect::new(CGPoint::new(24.0, 400.0), CGSize::new(460.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&show_src_chk, move |_| act(AppAction::ToggleOcrShowSource));
        doc.addSubview(&show_src_chk);

        let hide_border_chk = make_checkbox(
            self.mtm,
            tr(
                l,
                "캡쳐 영역 테두리 표시 안하기",
                "キャプチャ領域の枠を表示しない",
                "Hide capture area border",
            ),
            !ocr.show_capture_border,
        );
        hide_border_chk.setFrame(CGRect::new(CGPoint::new(24.0, 430.0), CGSize::new(340.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&hide_border_chk, move |_| act(AppAction::ToggleOcrCaptureBorder));
        doc.addSubview(&hide_border_chk);

        // Border opacity slider + Border color picker
        let b_op_prefix = tr(l, "캡쳐 영역 테두리 불투명도", "キャプチャ枠の不透明度", "Capture Border Opacity");
        let b_op_lbl = make_label(
            self.mtm,
            &format!("{b_op_prefix}: {}%", ocr.border_opacity),
            12.5,
            true,
            false,
        );
        b_op_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 464.0), CGSize::new(260.0, 18.0)));
        doc.addSubview(&b_op_lbl);

        let b_op_slider = make_slider(self.mtm, 0.0, 100.0, f64::from(ocr.border_opacity));
        b_op_slider.setFrame(CGRect::new(CGPoint::new(24.0, 486.0), CGSize::new(320.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let b_op_lbl_c = b_op_lbl.clone();
        self.hub.bind(&b_op_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let pct = v.round().clamp(0.0, 100.0) as u8;
            b_op_lbl_c.setStringValue(&NSString::from_str(&format!("{b_op_prefix}: {pct}%")));
            act(AppAction::SetOcrBorderOpacity(pct));
        });
        doc.addSubview(&b_op_slider);

        let b_col_lbl = make_label(
            self.mtm,
            tr(l, "테두리 색상", "枠の色", "Border Color"),
            12.5,
            true,
            false,
        );
        b_col_lbl.setFrame(CGRect::new(CGPoint::new(370.0, 464.0), CGSize::new(110.0, 18.0)));
        doc.addSubview(&b_col_lbl);

        let b_col_well = NSColorWell::initWithFrame(
            NSColorWell::alloc(self.mtm),
            CGRect::new(CGPoint::new(370.0, 484.0), CGSize::new(60.0, 28.0)),
        );
        b_col_well.setColor(&ns_color_hex(&ocr.border_color, 1.0));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&b_col_well, move |sender| {
            let color: Retained<NSColor> = unsafe { msg_send![sender, color] };
            act(AppAction::SetOcrBorderColor(hex_from_ns_color(&color)));
        });
        doc.addSubview(&b_col_well);

        let edit_ocr_btn = make_push_button(
            self.mtm,
            tr(
                l,
                "OCR 영역 편집 (캡쳐 · 번역 창)",
                "OCR領域を編集（キャプチャ・翻訳枠）",
                "Edit OCR Areas (Capture & Result)",
            ),
        );
        edit_ocr_btn.setFrame(CGRect::new(CGPoint::new(24.0, 528.0), CGSize::new(260.0, 30.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&edit_ocr_btn, move |_| {
            act(AppAction::CloseSettings);
            act(AppAction::ToggleEditOcr);
        });
        doc.addSubview(&edit_ocr_btn);

        // --- Section 4: OCR 번역 창 디자인 ---
        add_section(
            tr(l, "OCR 번역 창 스타일", "OCR翻訳ウィンドウのデザイン", "OCR Result Window Style"),
            580.0,
        );

        add_lbl(tr(l, "번역 글씨 폰트", "翻訳フォント", "Font"), 610.0);
        let font_pop = make_font_popup(self.mtm, &ocr.font);
        font_pop.setFrame(CGRect::new(CGPoint::new(24.0, 632.0), CGSize::new(380.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&font_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some((id, _)) = FONT_CHOICES.get(idx as usize)
            {
                act(AppAction::SetOcrFont((*id).to_owned()));
            }
        });
        doc.addSubview(&font_pop);

        let sz_prefix = tr(l, "글자 크기", "文字サイズ", "Font Size");
        let sz_lbl = make_label(
            self.mtm,
            &format!("{sz_prefix}: {} pt", ocr.font_size),
            12.5,
            true,
            false,
        );
        sz_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 672.0), CGSize::new(220.0, 18.0)));
        doc.addSubview(&sz_lbl);

        let sz_slider = make_slider(self.mtm, 12.0, 64.0, f64::from(ocr.font_size));
        sz_slider.setFrame(CGRect::new(CGPoint::new(24.0, 694.0), CGSize::new(320.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let sz_lbl_c = sz_lbl.clone();
        self.hub.bind(&sz_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let px = v.round().clamp(12.0, 64.0) as u16;
            sz_lbl_c.setStringValue(&NSString::from_str(&format!("{sz_prefix}: {px} pt")));
            act(AppAction::SetOcrFontSize(px));
        });
        doc.addSubview(&sz_slider);

        let col_lbl = make_label(self.mtm, tr(l, "글자 색상", "文字色", "Text Color"), 12.5, true, false);
        col_lbl.setFrame(CGRect::new(CGPoint::new(370.0, 672.0), CGSize::new(110.0, 18.0)));
        doc.addSubview(&col_lbl);

        let col_well = NSColorWell::initWithFrame(
            NSColorWell::alloc(self.mtm),
            CGRect::new(CGPoint::new(370.0, 692.0), CGSize::new(60.0, 28.0)),
        );
        col_well.setColor(&ns_color_hex(&ocr.text_color, 1.0));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&col_well, move |sender| {
            let color: Retained<NSColor> = unsafe { msg_send![sender, color] };
            act(AppAction::SetOcrTextColor(hex_from_ns_color(&color)));
        });
        doc.addSubview(&col_well);

        add_lbl(tr(l, "번역 창 배경 색상", "翻訳ウィンドウ背景色", "Result Window Background Color"), 734.0);
        let ocr_bg_well = NSColorWell::initWithFrame(
            NSColorWell::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 756.0), CGSize::new(60.0, 28.0)),
        );
        ocr_bg_well.setColor(&ns_color_hex(&ocr.bg_color, 1.0));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&ocr_bg_well, move |sender| {
            let color: Retained<NSColor> = unsafe { msg_send![sender, color] };
            act(AppAction::SetOcrBgColor(hex_from_ns_color(&color)));
        });
        doc.addSubview(&ocr_bg_well);

        for (i, (_, hex)) in BG_PRESETS.iter().enumerate() {
            let btn = make_push_button(self.mtm, bg_preset_label(l, hex));
            btn.setFrame(CGRect::new(
                CGPoint::new(96.0 + i as f64 * 104.0, 756.0),
                CGSize::new(96.0, 28.0),
            ));
            let act = Rc::clone(&self.on_action);
            let h = (*hex).to_owned();
            let well_c = ocr_bg_well.clone();
            self.hub.bind(&btn, move |_| {
                well_c.setColor(&ns_color_hex(&h, 1.0));
                act(AppAction::SetOcrBgColor(h.clone()));
            });
            doc.addSubview(&btn);
        }

        let op_prefix = tr(l, "번역 창 배경 불투명도", "翻訳ウィンドウ背景の不透明度", "Result Box Opacity");
        let op_lbl = make_label(
            self.mtm,
            &format!("{op_prefix}: {}%", ocr.bg_opacity),
            12.5,
            true,
            false,
        );
        op_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 798.0), CGSize::new(340.0, 18.0)));
        doc.addSubview(&op_lbl);

        let op_slider = make_slider(self.mtm, 0.0, 100.0, f64::from(ocr.bg_opacity));
        op_slider.setFrame(CGRect::new(CGPoint::new(24.0, 820.0), CGSize::new(360.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let op_lbl_c = op_lbl.clone();
        self.hub.bind(&op_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let pct = v.round().clamp(0.0, 100.0) as u8;
            op_lbl_c.setStringValue(&NSString::from_str(&format!("{op_prefix}: {pct}%")));
            act(AppAction::SetOcrBgOpacity(pct));
        });
        doc.addSubview(&op_slider);

        let lines_prefix = tr(l, "번역 창 최대 줄 수", "翻訳ウィンドウの最大行数", "Translation Max Lines");
        let line_unit = tr(l, "줄", "行", " lines");
        let lines_lbl = make_label(
            self.mtm,
            &format!("{lines_prefix}: {}{line_unit}", ocr.max_lines),
            12.5,
            true,
            false,
        );
        lines_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 860.0), CGSize::new(340.0, 18.0)));
        doc.addSubview(&lines_lbl);

        let lines_slider = make_slider(self.mtm, 1.0, 12.0, f64::from(ocr.max_lines));
        lines_slider.setFrame(CGRect::new(CGPoint::new(24.0, 882.0), CGSize::new(320.0, 22.0)));
        let act = Rc::clone(&self.on_action);
        let lines_lbl_c = lines_lbl.clone();
        self.hub.bind(&lines_slider, move |sender| {
            let v: f64 = unsafe { msg_send![sender, doubleValue] };
            let n = v.round().clamp(1.0, 12.0) as u8;
            lines_lbl_c.setStringValue(&NSString::from_str(&format!("{lines_prefix}: {n}{line_unit}")));
            act(AppAction::SetOcrMaxLines(n));
        });
        doc.addSubview(&lines_slider);

        scroll.setDocumentView(Some(&doc));
        self.detail_view.addSubview(&scroll);
    }

    fn build_tab_record(&self, st: &AppState, l: UiLang) {
        let pane_w = WIN_W - SIDEBAR_W;
        let doc_h = 920.0;

        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(self.mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w, WIN_H)),
        );
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);

        let doc = FlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w - 16.0, doc_h)),
        );

        let preview_prefix = tr(l, "파일명 미리보기", "ファイル名プレビュー", "Filename preview");
        let add_section = |title: &str, y: f64| {
            let lbl = make_label(self.mtm, title, 15.5, true, false);
            lbl.setFrame(CGRect::new(CGPoint::new(24.0, y), CGSize::new(500.0, 22.0)));
            doc.addSubview(&lbl);
        };
        let add_lbl = |title: &str, x: f64, y: f64, w: f64| {
            let lbl = make_label(self.mtm, title, 12.0, true, false);
            lbl.setFrame(CGRect::new(CGPoint::new(x, y), CGSize::new(w, 18.0)));
            doc.addSubview(&lbl);
        };

        // ===================================================================
        // Section 1: 녹취록 (음성인식 기록)
        // ===================================================================
        add_section(
            tr(l, "녹취록 (음성인식 기록)", "文字起こし（音声認識記録）", "Transcript (Speech Recording)"),
            18.0,
        );

        let rec_chk = make_checkbox(
            self.mtm,
            tr(l, "녹취록 작성 켜기", "文字起こし記録を有効にする", "Enable Transcript Recording"),
            st.prefs.record_enabled,
        );
        rec_chk.setFrame(CGRect::new(CGPoint::new(24.0, 48.0), CGSize::new(250.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&rec_chk, move |_| act(AppAction::ToggleRecord));
        doc.addSubview(&rec_chk);

        let tr_chk = make_checkbox(
            self.mtm,
            tr(l, "번역 자막도 함께 기록하기", "翻訳字幕も一緒に記録する", "Include Translation"),
            st.prefs.record_translation,
        );
        tr_chk.setFrame(CGRect::new(CGPoint::new(280.0, 48.0), CGSize::new(250.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&tr_chk, move |sender| {
            let state: isize = unsafe { msg_send![sender, state] };
            act(AppAction::SetRecordTranslation(state == NSControlStateValueOn));
        });
        doc.addSubview(&tr_chk);

        let stt_state = Rc::new(RefCell::new((
            st.prefs.record_prefix.clone(),
            st.prefs.record_datetime_format.clone(),
            st.prefs.record_file_format.clone(),
        )));

        let stt_preview_lbl = make_label(
            self.mtm,
            &format!(
                "{preview_prefix}: {}",
                build_record_filename(
                    &st.prefs.record_prefix,
                    &st.prefs.record_datetime_format,
                    &st.prefs.record_file_format,
                    chrono::Local::now(),
                )
            ),
            11.5,
            false,
            true,
        );
        stt_preview_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 206.0), CGSize::new(520.0, 18.0)));
        doc.addSubview(&stt_preview_lbl);

        // File format + File prefix
        add_lbl(tr(l, "파일 형식", "ファイル形式", "File Format"), 24.0, 82.0, 180.0);
        let fmt_pop = make_record_format_popup(self.mtm, &st.prefs.record_file_format);
        fmt_pop.setFrame(CGRect::new(CGPoint::new(24.0, 102.0), CGSize::new(190.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        let st_rc = Rc::clone(&stt_state);
        let pv_lbl = stt_preview_lbl.clone();
        self.hub.bind(&fmt_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some((code, _)) = RECORD_FILE_FORMATS.get(idx as usize)
            {
                st_rc.borrow_mut().2 = (*code).to_owned();
                let (ref p, ref d, ref f) = *st_rc.borrow();
                let sample = build_record_filename(p, d, f, chrono::Local::now());
                pv_lbl.setStringValue(&NSString::from_str(&format!("{preview_prefix}: {sample}")));
                act(AppAction::SetRecordFileFormat((*code).to_owned()));
            }
        });
        doc.addSubview(&fmt_pop);

        add_lbl(tr(l, "파일 접두사", "ファイル接頭辞", "File Prefix"), 230.0, 82.0, 260.0);
        let prefix_field = make_text_input(self.mtm, &st.prefs.record_prefix, "Scripter");
        prefix_field.setFrame(CGRect::new(CGPoint::new(230.0, 104.0), CGSize::new(280.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        let st_rc = Rc::clone(&stt_state);
        let pv_lbl = stt_preview_lbl.clone();
        self.hub.bind_text(&prefix_field, move |val| {
            st_rc.borrow_mut().0 = val.clone();
            let (ref p, ref d, ref f) = *st_rc.borrow();
            let sample = build_record_filename(p, d, f, chrono::Local::now());
            pv_lbl.setStringValue(&NSString::from_str(&format!("{preview_prefix}: {sample}")));
            act(AppAction::SetRecordPrefix(val));
        });
        doc.addSubview(&prefix_field);

        // Date/Time format preset + custom input
        add_lbl(
            tr(l, "날짜 · 시간 형식 (프리셋 / 직접 입력)", "日時フォーマット（プリセット / 直接入力）", "Date & Time Format (Preset / Custom)"),
            24.0,
            142.0,
            460.0,
        );
        let dt_field = make_text_input(
            self.mtm,
            &st.prefs.record_datetime_format,
            "YYYY-MM-DD_HH-mm-ss",
        );
        dt_field.setFrame(CGRect::new(CGPoint::new(240.0, 164.0), CGSize::new(270.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        let st_rc = Rc::clone(&stt_state);
        let pv_lbl = stt_preview_lbl.clone();
        self.hub.bind_text(&dt_field, move |val| {
            st_rc.borrow_mut().1 = val.clone();
            let (ref p, ref d, ref f) = *st_rc.borrow();
            let sample = build_record_filename(p, d, f, chrono::Local::now());
            pv_lbl.setStringValue(&NSString::from_str(&format!("{preview_prefix}: {sample}")));
            act(AppAction::SetRecordDatetimeFormat(val));
        });
        doc.addSubview(&dt_field);

        let dt_pop = make_datetime_preset_popup(self.mtm, &st.prefs.record_datetime_format, l);
        dt_pop.setFrame(CGRect::new(CGPoint::new(24.0, 162.0), CGSize::new(206.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        let st_rc = Rc::clone(&stt_state);
        let pv_lbl = stt_preview_lbl.clone();
        let dt_field_c = dt_field.clone();
        self.hub.bind(&dt_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(pat) = RECORD_DATETIME_PRESETS.get(idx as usize)
            {
                dt_field_c.setStringValue(&NSString::from_str(pat));
                st_rc.borrow_mut().1 = (*pat).to_owned();
                let (ref p, ref d, ref f) = *st_rc.borrow();
                let sample = build_record_filename(p, d, f, chrono::Local::now());
                pv_lbl.setStringValue(&NSString::from_str(&format!("{preview_prefix}: {sample}")));
                act(AppAction::SetRecordDatetimeFormat((*pat).to_owned()));
            }
        });
        doc.addSubview(&dt_pop);

        add_lbl(tr(l, "저장 폴더", "保存先フォルダ", "Save Folder"), 24.0, 236.0, 200.0);
        let dir_lbl = make_label(self.mtm, &st.prefs.record_dir, 12.0, false, false);
        dir_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 256.0), CGSize::new(510.0, 20.0)));
        doc.addSubview(&dir_lbl);

        let pick_btn = make_push_button(self.mtm, tr(l, "폴더 선택...", "フォルダを選択...", "Choose Folder..."));
        pick_btn.setFrame(CGRect::new(CGPoint::new(24.0, 282.0), CGSize::new(145.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&pick_btn, move |_| act(AppAction::PickRecordDir));
        doc.addSubview(&pick_btn);

        let reset_btn = make_push_button(self.mtm, tr(l, "Downloads로 초기화", "Downloads に戻す", "Reset to Downloads"));
        reset_btn.setFrame(CGRect::new(CGPoint::new(180.0, 282.0), CGSize::new(175.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&reset_btn, move |_| act(AppAction::ResetRecordDir));
        doc.addSubview(&reset_btn);

        if !st.current_record_file.is_empty() {
            let cur_prefix = tr(l, "현재 기록 파일", "現在の記録ファイル", "Current file");
            let cur = make_label(
                self.mtm,
                &format!("{cur_prefix}: {}", st.current_record_file),
                11.0,
                false,
                true,
            );
            cur.setFrame(CGRect::new(CGPoint::new(24.0, 318.0), CGSize::new(520.0, 26.0)));
            doc.addSubview(&cur);
        }

        // ===================================================================
        // Section 2: 캡쳐내용 기록 (화면 OCR 기록)
        // ===================================================================
        let y2 = 368.0;
        let ocr = &st.prefs.ocr;
        add_section(
            tr(l, "캡쳐내용 기록 (화면 OCR 기록)", "キャプチャ内容記録（画面OCR記録）", "OCR Capture Recording"),
            y2,
        );

        let ocr_rec_chk = make_checkbox(
            self.mtm,
            tr(l, "캡쳐내용 기록 켜기", "キャプチャ内容記録を有効にする", "Enable OCR Recording"),
            ocr.record_enabled,
        );
        ocr_rec_chk.setFrame(CGRect::new(CGPoint::new(24.0, y2 + 30.0), CGSize::new(250.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&ocr_rec_chk, move |_| act(AppAction::ToggleOcrRecord));
        doc.addSubview(&ocr_rec_chk);

        let ocr_src_chk = make_checkbox(
            self.mtm,
            tr(l, "OCR 원문도 함께 기록하기", "OCR原文も一緒に記録する", "Include OCR Source Text"),
            ocr.record_include_source,
        );
        ocr_src_chk.setFrame(CGRect::new(CGPoint::new(280.0, y2 + 30.0), CGSize::new(250.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&ocr_src_chk, move |sender| {
            let state: isize = unsafe { msg_send![sender, state] };
            act(AppAction::SetOcrRecordIncludeSource(state == NSControlStateValueOn));
        });
        doc.addSubview(&ocr_src_chk);

        let ocr_state = Rc::new(RefCell::new((
            ocr.record_prefix.clone(),
            ocr.record_datetime_format.clone(),
            ocr.record_file_format.clone(),
        )));

        let ocr_preview_lbl = make_label(
            self.mtm,
            &format!(
                "{preview_prefix}: {}",
                build_record_filename(
                    &ocr.record_prefix,
                    &ocr.record_datetime_format,
                    &ocr.record_file_format,
                    chrono::Local::now(),
                )
            ),
            11.5,
            false,
            true,
        );
        ocr_preview_lbl.setFrame(CGRect::new(CGPoint::new(24.0, y2 + 188.0), CGSize::new(520.0, 18.0)));
        doc.addSubview(&ocr_preview_lbl);

        // OCR File format + File prefix
        add_lbl(tr(l, "파일 형식", "ファイル形式", "File Format"), 24.0, y2 + 64.0, 180.0);
        let ocr_fmt_pop = make_record_format_popup(self.mtm, &ocr.record_file_format);
        ocr_fmt_pop.setFrame(CGRect::new(CGPoint::new(24.0, y2 + 84.0), CGSize::new(190.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        let st_rc = Rc::clone(&ocr_state);
        let pv_lbl = ocr_preview_lbl.clone();
        self.hub.bind(&ocr_fmt_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some((code, _)) = RECORD_FILE_FORMATS.get(idx as usize)
            {
                st_rc.borrow_mut().2 = (*code).to_owned();
                let (ref p, ref d, ref f) = *st_rc.borrow();
                let sample = build_record_filename(p, d, f, chrono::Local::now());
                pv_lbl.setStringValue(&NSString::from_str(&format!("{preview_prefix}: {sample}")));
                act(AppAction::SetOcrRecordFileFormat((*code).to_owned()));
            }
        });
        doc.addSubview(&ocr_fmt_pop);

        add_lbl(tr(l, "파일 접두사", "ファイル接頭辞", "File Prefix"), 230.0, y2 + 64.0, 260.0);
        let ocr_prefix_field = make_text_input(self.mtm, &ocr.record_prefix, "Scripter_OCR");
        ocr_prefix_field.setFrame(CGRect::new(CGPoint::new(230.0, y2 + 86.0), CGSize::new(280.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        let st_rc = Rc::clone(&ocr_state);
        let pv_lbl = ocr_preview_lbl.clone();
        self.hub.bind_text(&ocr_prefix_field, move |val| {
            st_rc.borrow_mut().0 = val.clone();
            let (ref p, ref d, ref f) = *st_rc.borrow();
            let sample = build_record_filename(p, d, f, chrono::Local::now());
            pv_lbl.setStringValue(&NSString::from_str(&format!("{preview_prefix}: {sample}")));
            act(AppAction::SetOcrRecordPrefix(val));
        });
        doc.addSubview(&ocr_prefix_field);

        // OCR Date/Time format preset + custom input
        add_lbl(
            tr(l, "날짜 · 시간 형식 (프리셋 / 직접 입력)", "日時フォーマット（プリセット / 直接入力）", "Date & Time Format (Preset / Custom)"),
            24.0,
            y2 + 124.0,
            460.0,
        );
        let ocr_dt_field = make_text_input(
            self.mtm,
            &ocr.record_datetime_format,
            "YYYY-MM-DD_HH-mm-ss",
        );
        ocr_dt_field.setFrame(CGRect::new(CGPoint::new(240.0, y2 + 146.0), CGSize::new(270.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        let st_rc = Rc::clone(&ocr_state);
        let pv_lbl = ocr_preview_lbl.clone();
        self.hub.bind_text(&ocr_dt_field, move |val| {
            st_rc.borrow_mut().1 = val.clone();
            let (ref p, ref d, ref f) = *st_rc.borrow();
            let sample = build_record_filename(p, d, f, chrono::Local::now());
            pv_lbl.setStringValue(&NSString::from_str(&format!("{preview_prefix}: {sample}")));
            act(AppAction::SetOcrRecordDatetimeFormat(val));
        });
        doc.addSubview(&ocr_dt_field);

        let ocr_dt_pop = make_datetime_preset_popup(self.mtm, &ocr.record_datetime_format, l);
        ocr_dt_pop.setFrame(CGRect::new(CGPoint::new(24.0, y2 + 144.0), CGSize::new(206.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        let st_rc = Rc::clone(&ocr_state);
        let pv_lbl = ocr_preview_lbl.clone();
        let ocr_dt_field_c = ocr_dt_field.clone();
        self.hub.bind(&ocr_dt_pop, move |sender| {
            let idx: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            if idx >= 0
                && let Some(pat) = RECORD_DATETIME_PRESETS.get(idx as usize)
            {
                ocr_dt_field_c.setStringValue(&NSString::from_str(pat));
                st_rc.borrow_mut().1 = (*pat).to_owned();
                let (ref p, ref d, ref f) = *st_rc.borrow();
                let sample = build_record_filename(p, d, f, chrono::Local::now());
                pv_lbl.setStringValue(&NSString::from_str(&format!("{preview_prefix}: {sample}")));
                act(AppAction::SetOcrRecordDatetimeFormat((*pat).to_owned()));
            }
        });
        doc.addSubview(&ocr_dt_pop);

        add_lbl(tr(l, "저장 폴더", "保存先フォルダ", "Save Folder"), 24.0, y2 + 218.0, 200.0);
        let ocr_dir_lbl = make_label(self.mtm, &ocr.record_dir, 12.0, false, false);
        ocr_dir_lbl.setFrame(CGRect::new(CGPoint::new(24.0, y2 + 238.0), CGSize::new(510.0, 20.0)));
        doc.addSubview(&ocr_dir_lbl);

        let ocr_pick_btn = make_push_button(self.mtm, tr(l, "폴더 선택...", "フォルダを選択...", "Choose Folder..."));
        ocr_pick_btn.setFrame(CGRect::new(CGPoint::new(24.0, y2 + 264.0), CGSize::new(145.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&ocr_pick_btn, move |_| act(AppAction::PickOcrRecordDir));
        doc.addSubview(&ocr_pick_btn);

        let ocr_reset_btn = make_push_button(self.mtm, tr(l, "Downloads로 초기화", "Downloads に戻す", "Reset to Downloads"));
        ocr_reset_btn.setFrame(CGRect::new(CGPoint::new(180.0, y2 + 264.0), CGSize::new(175.0, 28.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&ocr_reset_btn, move |_| act(AppAction::ResetOcrRecordDir));
        doc.addSubview(&ocr_reset_btn);

        if !st.current_ocr_record_file.is_empty() {
            let cur_prefix = tr(l, "현재 기록 파일", "現在の記録ファイル", "Current file");
            let cur = make_label(
                self.mtm,
                &format!("{cur_prefix}: {}", st.current_ocr_record_file),
                11.0,
                false,
                true,
            );
            cur.setFrame(CGRect::new(CGPoint::new(24.0, y2 + 300.0), CGSize::new(520.0, 26.0)));
            doc.addSubview(&cur);
        }

        let fmt_hint = make_label(
            self.mtm,
            tr(
                l,
                "형식 토큰: YYYY(년), MM(월), DD(일), HH(시), mm(분), ss(초) 또는 %Y-%m-%d_%H-%M-%S",
                "書式トークン: YYYY(年), MM(月), DD(日), HH(時), mm(分), ss(秒) または %Y-%m-%d_%H-%M-%S",
                "Tokens: YYYY, MM, DD, HH, mm, ss or strftime like %Y-%m-%d_%H-%M-%S",
            ),
            11.0,
            false,
            true,
        );
        fmt_hint.setFrame(CGRect::new(CGPoint::new(24.0, y2 + 340.0), CGSize::new(520.0, 20.0)));
        doc.addSubview(&fmt_hint);

        scroll.setDocumentView(Some(&doc));
        self.detail_view.addSubview(&scroll);
    }

    fn build_tab_shortcuts(&self, st: &AppState, l: UiLang) {
        let pane_w = WIN_W - SIDEBAR_W;
        let doc_h = 560.0;

        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(self.mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w, WIN_H)),
        );
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);

        let doc = FlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w - 16.0, doc_h)),
        );

        let heading = make_label(
            self.mtm,
            tr(l, "전역 단축키", "グローバルショートカット", "Global Shortcuts"),
            17.0,
            true,
            false,
        );
        heading.setFrame(CGRect::new(CGPoint::new(24.0, 18.0), CGSize::new(500.0, 24.0)));
        doc.addSubview(&heading);

        let hint = make_label(
            self.mtm,
            tr(
                l,
                "단축키 버튼을 클릭한 뒤 원하는 키 조합(예: ⌘⇧L)을 누르세요. (Esc로 취소)",
                "ボタンをクリックして希望のキー組み合わせ(例: ⌘⇧L)を押してください。(Escでキャンセル)",
                "Click a shortcut button and press a key combination (e.g. ⌘⇧L). Press Esc to cancel.",
            ),
            11.5,
            false,
            true,
        );
        hint.setFrame(CGRect::new(CGPoint::new(24.0, 48.0), CGSize::new(530.0, 18.0)));
        doc.addSubview(&hint);

        let rows: [(&str, ShortcutField, &str); 10] = [
            (tr(l, "음성인식 켜기 / 끄기", "音声認識 開始 / 停止", "Toggle Speech Recognition"), ShortcutField::ToggleMic, &st.prefs.shortcuts.toggle_mic),
            (tr(l, "출력된 자막 지우기", "表示中の字幕を消去", "Clear Captions"), ShortcutField::Clear, &st.prefs.shortcuts.clear),
            (tr(l, "실시간 번역 켜기 / 끄기", "リアルタイム翻訳 オン / オフ", "Toggle Translation"), ShortcutField::ToggleTranslate, &st.prefs.shortcuts.toggle_translate),
            (tr(l, "자막 보이기 / 가리기", "字幕 表示 / 非表示", "Show / Hide Captions"), ShortcutField::ToggleHide, &st.prefs.shortcuts.toggle_hide),
            (tr(l, "녹취록 작성 켜기 / 끄기", "文字起こし記録 オン / オフ", "Toggle Transcript Recording"), ShortcutField::ToggleRecord, &st.prefs.shortcuts.toggle_record),
            (tr(l, "음성인식 언어 전환", "音声認識言語を切り替え", "Cycle Speech Language"), ShortcutField::CycleStt, &st.prefs.shortcuts.cycle_stt),
            (tr(l, "번역 언어 전환", "翻訳言語を切り替え", "Cycle Target Language"), ShortcutField::CycleTarget, &st.prefs.shortcuts.cycle_target),
            (tr(l, "화면 OCR 켜기 / 끄기", "画面OCR オン / オフ", "Toggle Screen OCR"), ShortcutField::ToggleOcr, &st.prefs.shortcuts.toggle_ocr),
            (tr(l, "OCR 영역 편집", "OCR領域を編集", "Edit OCR Areas"), ShortcutField::EditOcrCapture, &st.prefs.shortcuts.edit_ocr_capture),
            (tr(l, "투명 플로팅 모드(전체화면)", "透明フローティング(全画面)", "Transparent Floating (Full)"), ShortcutField::ToggleFloating, &st.prefs.shortcuts.toggle_floating),
        ];

        let active_rec = *self.recording_shortcut.borrow();
        let waiting_lbl = tr(l, "키 조합 입력 대기 중...", "キー入力待機中...", "Press key combination...");
        for (i, (label, field, accel)) in rows.iter().enumerate() {
            let y = 78.0 + i as f64 * 40.0;
            let lbl = make_label(self.mtm, label, 13.0, false, false);
            lbl.setFrame(CGRect::new(CGPoint::new(24.0, y + 5.0), CGSize::new(240.0, 20.0)));
            doc.addSubview(&lbl);

            let btn_title = if active_rec == Some(*field) {
                waiting_lbl.to_owned()
            } else {
                format_shortcut_display(accel)
            };
            let btn = make_push_button(self.mtm, &btn_title);
            btn.setFrame(CGRect::new(CGPoint::new(280.0, y), CGSize::new(190.0, 28.0)));
            let rec_rc = Rc::clone(&self.recording_shortcut);
            let rebuild_rc = Rc::clone(&self.on_tab_change);
            let f = *field;
            self.hub.bind(&btn, move |_| {
                *rec_rc.borrow_mut() = Some(f);
                let cb = rebuild_rc.borrow().clone();
                if let Some(cb) = cb {
                    cb();
                }
            });
            doc.addSubview(&btn);
        }

        let reset_btn = make_push_button(
            self.mtm,
            tr(l, "단축키 기본값으로 초기화", "ショートカットを初期化", "Reset Default Shortcuts"),
        );
        reset_btn.setFrame(CGRect::new(CGPoint::new(24.0, 492.0), CGSize::new(210.0, 30.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&reset_btn, move |_| act(AppAction::ResetShortcuts));
        doc.addSubview(&reset_btn);

        scroll.setDocumentView(Some(&doc));
        self.detail_view.addSubview(&scroll);
    }

    fn build_tab_permissions(&self, l: UiLang) {
        let pane_w = WIN_W - SIDEBAR_W;
        let doc_h = 560.0;
        let card_w = pane_w - 64.0;

        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(self.mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w, WIN_H)),
        );
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);

        let doc = FlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(pane_w - 16.0, doc_h)),
        );

        let snap = check_permissions();

        let heading = make_label(
            self.mtm,
            tr(l, "macOS 시스템 권한 설정", "macOS システム権限設定", "macOS System Permissions"),
            17.0,
            true,
            false,
        );
        heading.setFrame(CGRect::new(CGPoint::new(24.0, 18.0), CGSize::new(card_w, 24.0)));
        doc.addSubview(&heading);

        let desc = make_label(
            self.mtm,
            tr(
                l,
                "실시간 화면 OCR·시스템 오디오 루프백·음성인식을 위해 아래 권한을 허용해 주세요.\n권한 변경 사항은 자동으로 감지되어 실시간으로 상태가 갱신됩니다.",
                "リアルタイム画面OCR・ループバック・音声認識のため、以下の権限を許可してください。\n権限の変更は自動検知され、リアルタイムで状態が更新されます。",
                "Grant the permissions below for live Screen OCR, loopback audio, and speech capture.\nChanges are detected automatically and reflected here in real time.",
            ),
            11.8,
            false,
            true,
        );
        desc.setFrame(CGRect::new(CGPoint::new(24.0, 48.0), CGSize::new(card_w, 36.0)));
        doc.addSubview(&desc);

        let add_perm_card = |y: f64,
                             title: &str,
                             subtitle: &str,
                             granted: Option<bool>,
                             required: bool,
                             on_open: Box<dyn Fn()>| {
            let card = FlippedView::new(
                self.mtm,
                CGRect::new(CGPoint::new(24.0, y), CGSize::new(card_w, 74.0)),
            );
            card.setWantsLayer(true);
            unsafe {
                if let Some(layer) = card.layer() {
                    let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.5, 0.5, 0.55, 0.10)
                        .CGColor();
                    let _: () = msg_send![&*layer, setBackgroundColor: &*bg];
                    let _: () = msg_send![&*layer, setCornerRadius: 10.0_f64];
                }
            }

            let text_w = (card_w - 156.0).max(200.0);
            let t_lbl = make_label(self.mtm, title, 13.0, true, false);
            t_lbl.setFrame(CGRect::new(CGPoint::new(14.0, 10.0), CGSize::new(text_w, 18.0)));
            card.addSubview(&t_lbl);

            let sub_lbl = make_label(self.mtm, subtitle, 11.2, false, true);
            sub_lbl.setFrame(CGRect::new(CGPoint::new(14.0, 31.0), CGSize::new(text_w, 34.0)));
            wrap_lines(&sub_lbl);
            card.addSubview(&sub_lbl);

            let known = granted.is_some();
        let granted = granted == Some(true);
        let badge_txt = if !known {
            tr(l, "소리 재생 시 확인", "音の再生で確認", "Play audio to test")
        } else if granted {
                tr(l, "✓ 허용됨", "✓ 許可済み", "✓ Granted")
            } else if required {
                tr(l, "⚠ 권한 필요", "⚠ 権限が必要", "⚠ Required")
            } else {
                tr(l, "미설정", "未設定", "Not Set")
            };
            let badge = make_label(self.mtm, badge_txt, 11.5, true, false);
            badge.setFrame(CGRect::new(
                CGPoint::new(card_w - 134.0, 10.0),
                CGSize::new(122.0, 18.0),
            ));
            let badge_color = if !known {
            NSColor::secondaryLabelColor()
        } else if granted {
                ns_color_hex("#16a34a", 1.0)
            } else if required {
                ns_color_hex("#ea580c", 1.0)
            } else {
                NSColor::secondaryLabelColor()
            };
            badge.setTextColor(Some(&badge_color));
            card.addSubview(&badge);

            let btn_title = if granted {
                tr(l, "설정 열기", "設定を開く", "Open Settings")
            } else {
                tr(l, "권한 설정 열기", "権限設定を開く", "Open Settings")
            };
            let btn = make_push_button(self.mtm, btn_title);
            btn.setFrame(CGRect::new(
                CGPoint::new(card_w - 138.0, 35.0),
                CGSize::new(126.0, 28.0),
            ));
            if known && !granted && required {
                btn.setContentTintColor(Some(&NSColor::controlAccentColor()));
            }
            self.hub.bind(&btn, move |_| on_open());
            card.addSubview(&btn);

            doc.addSubview(&card);
        };

        // 1. Screen Recording (OCR)
        add_perm_card(
            94.0,
            tr(
                l,
                "화면 녹음 (필수 · 화면 OCR)",
                "画面収録（必須・画面OCR）",
                "Screen Recording (Required · Screen OCR)",
            ),
            tr(
                l,
                "선택한 화면 영역의 글자를 실시간 OCR 인식하고 번역하는 데 사용됩니다.",
                "選択した画面領域の文字をリアルタイムOCR認識・翻訳するために使用します。",
                "Used to capture and translate text from your selected screen region.",
            ),
            Some(snap.screen_capture),
            true,
            Box::new(|| {
                let _ = request_screen_capture_access_once();
                open_privacy_pane("Privacy_ScreenCapture");
            }),
        );

        // 2. System Audio Recording (PC playback loopback speech recognition)
        add_perm_card(
            178.0,
            tr(
                l,
                "시스템 오디오 녹음 (필수 · PC 재생음 음성인식)",
                "システムオーディオ収録（必須・PC再生音の音声認識）",
                "System Audio Recording (Required · Loopback Speech)",
            ),
            tr(
                l,
                "화상회의·동영상 재생음을 루프백으로 받아 실시간 음성인식·번역에 사용됩니다.",
                "会議や動画の再生音をループバック取得してリアルタイム音声認識・翻訳に使用します。",
                "Used to capture PC playback audio (meetings, videos) for live speech captions.",
            ),
            snap.system_audio_heard.then_some(true), // None: nothing heard yet, consent unknown
            true,
            Box::new(|| {
                std::thread::spawn(|| {
                    let _ = crate::loopback::probe_system_audio_capture();
                });
                open_privacy_pane("Privacy_ScreenCapture");
            }),
        );

        // 3. Microphone
        let mic_ok = snap.microphone == MicAuthStatus::Authorized;
        add_perm_card(
            262.0,
            tr(
                l,
                "마이크 접근 권한 (필수 · 마이크 음성인식)",
                "マイクアクセス権限（必須・マイク音声認識）",
                "Microphone Access (Required · Mic Speech)",
            ),
            tr(
                l,
                "마이크를 통한 실시간 음성인식 및 자막 생성에 사용됩니다.",
                "マイクを使ったリアルタイム音声認識・字幕生成に使用します。",
                "Used for real-time microphone speech recognition and captions.",
            ),
            Some(mic_ok),
            true,
            Box::new(|| {
                if microphone_auth_status() == MicAuthStatus::NotDetermined {
                    request_microphone_access_once();
                } else {
                    open_privacy_pane("Privacy_Microphone");
                }
            }),
        );

        // 4. Accessibility (recommended for global hotkeys)
        add_perm_card(
            346.0,
            tr(
                l,
                "손쉬운 사용 (권장 · 전역 단축키)",
                "アクセシビリティ（推奨・グローバルショートカット）",
                "Accessibility (Recommended · Global Shortcuts)",
            ),
            tr(
                l,
                "다른 앱 사용 중에도 ⌘⇧O / ⌘⇧L / ⌘⇧K 전역 단축키를 감지합니다.",
                "他アプリ使用中でも ⌘⇧O / ⌘⇧L / ⌘⇧K ショートカットを安定動作させます。",
                "Ensures global shortcuts (⌘⇧O / ⌘⇧L / ⌘⇧K) work across all apps.",
            ),
            Some(snap.accessibility),
            false,
            Box::new(|| {
                open_privacy_pane("Privacy_Accessibility");
            }),
        );

        // Helpful tip card
        let tip_card = FlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(24.0, 430.0), CGSize::new(card_w, 44.0)),
        );
        tip_card.setWantsLayer(true);
        unsafe {
            if let Some(layer) = tip_card.layer() {
                let bg =
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.58, 0.12, 0.14).CGColor();
                let _: () = msg_send![&*layer, setBackgroundColor: &*bg];
                let _: () = msg_send![&*layer, setCornerRadius: 8.0_f64];
            }
        }
        let tip_lbl = make_label(
            self.mtm,
            tr(
                l,
                "※ 시스템 설정에 이미 켜져 있는데도 '권한 필요'로 표시되면, Scripter를 [-]로 삭제 후 [+]로 다시 추가하거나 토글을 껐다 켜 주세요.",
                "※ 設定が既にオンでも「権限が必要」と出る場合、Scripterを［-］で削除して再追加するかオフ→オンにしてください。",
                "Note: If already ON in System Settings, remove Scripter with [-] and re-add (or toggle Off→On).",
            ),
            11.0,
            false,
            false,
        );
        tip_lbl.setFrame(CGRect::new(
            CGPoint::new(12.0, 7.0),
            CGSize::new(card_w - 24.0, 32.0),
        ));
        wrap_lines(&tip_lbl);
        tip_card.addSubview(&tip_lbl);
        doc.addSubview(&tip_card);

        // Bottom live status + restart button
        let status_txt = if !snap.missing_essential() {
            granted_status_text(l, snap.system_audio_heard)
        } else {
            tr(
                l,
                "● 권한 변경 사항을 자동으로 확인하는 중입니다...",
                "● 権限の変更を自動で監視しています...",
                "● Automatically checking for permission changes...",
            )
        };
        let status_lbl = make_label(self.mtm, status_txt, 12.0, true, snap.missing_essential());
        status_lbl.setFrame(CGRect::new(
            CGPoint::new(24.0, 496.0),
            CGSize::new(card_w - 150.0, 22.0),
        ));
        if !snap.missing_essential() {
            status_lbl.setTextColor(Some(&ns_color_hex("#16a34a", 1.0)));
        }
        doc.addSubview(&status_lbl);

        let restart_btn = make_push_button(
            self.mtm,
            tr(l, "앱 재시작", "アプリを再起動", "Restart App"),
        );
        restart_btn.setFrame(CGRect::new(
            CGPoint::new(24.0 + card_w - 130.0, 492.0),
            CGSize::new(130.0, 30.0),
        ));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&restart_btn, move |_| act(AppAction::RestartApp));
        doc.addSubview(&restart_btn);

        scroll.setDocumentView(Some(&doc));
        self.detail_view.addSubview(&scroll);
    }

    fn build_tab_reset(&self, l: UiLang) {
        self.add_heading(tr(l, "초기화", "リセット", "Reset"), 20.0);
        let desc = make_label(
            self.mtm,
            tr(
                l,
                "배경·자막 테마, 위치, 단축키, 녹취록 경로를 모두 처음 기본값으로 되돌립니다.",
                "背景・字幕デザイン、配置、ショートカット、保存先をすべて初期値に戻します。",
                "Reset all design, layout, shortcut, and transcript settings back to factory defaults.",
            ),
            12.5,
            false,
            true,
        );
        desc.setFrame(CGRect::new(CGPoint::new(24.0, 62.0), CGSize::new(520.0, 22.0)));
        self.detail_view.addSubview(&desc);

        let btn = make_push_button(
            self.mtm,
            tr(l, "모든 설정 기본값으로 초기화", "すべての設定を初期値に戻す", "Reset All Settings"),
        );
        btn.setFrame(CGRect::new(CGPoint::new(24.0, 102.0), CGSize::new(230.0, 32.0)));
        btn.setContentTintColor(Some(&NSColor::systemRedColor()));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&btn, move |_| act(AppAction::ResetAllPrefs));
        self.detail_view.addSubview(&btn);
    }

    fn add_heading(&self, text: &str, y: f64) {
        let lbl = make_label(self.mtm, text, 17.0, true, false);
        lbl.setFrame(CGRect::new(CGPoint::new(24.0, y), CGSize::new(500.0, 24.0)));
        self.detail_view.addSubview(&lbl);
    }

    fn add_field_label(&self, text: &str, y: f64) {
        let lbl = make_label(self.mtm, text, 12.5, true, false);
        lbl.setFrame(CGRect::new(CGPoint::new(24.0, y), CGSize::new(400.0, 18.0)));
        self.detail_view.addSubview(&lbl);
    }
}

fn clear_subviews(view: &NSView) {
    let subs = view.subviews();
    for i in (0..subs.count()).rev() {
        subs.objectAtIndex(i).removeFromSuperview();
    }
}

fn make_label(
    mtm: MainThreadMarker,
    text: &str,
    size: f64,
    bold: bool,
    secondary: bool,
) -> Retained<NSTextField> {
    let tf = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    let weight = if bold {
        unsafe { NSFontWeightSemibold }
    } else {
        unsafe { NSFontWeightMedium }
    };
    let font = if bold && size >= 16.0 {
        NSFont::systemFontOfSize_weight(size, unsafe { NSFontWeightBold })
    } else {
        NSFont::systemFontOfSize_weight(size, weight)
    };
    tf.setFont(Some(&font));
    let text_color = if secondary {
        NSColor::secondaryLabelColor()
    } else {
        NSColor::labelColor()
    };
    tf.setTextColor(Some(&text_color));
    tf
}

fn make_push_button(mtm: MainThreadMarker, title: &str) -> Retained<NSButton> {
    let btn = NSButton::initWithFrame(
        NSButton::alloc(mtm),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(120.0, 28.0)),
    );
    btn.setTitle(&NSString::from_str(title));
    btn.setBezelStyle(NSBezelStyle::Push);
    btn.setButtonType(NSButtonType::MomentaryPushIn);
    btn
}

fn make_checkbox(mtm: MainThreadMarker, title: &str, checked: bool) -> Retained<NSButton> {
    let btn = NSButton::initWithFrame(
        NSButton::alloc(mtm),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(220.0, 24.0)),
    );
    btn.setTitle(&NSString::from_str(title));
    btn.setButtonType(NSButtonType::Switch);
    btn.setState(if checked {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    btn
}

fn make_slider(mtm: MainThreadMarker, min: f64, max: f64, val: f64) -> Retained<NSSlider> {
    let s = NSSlider::initWithFrame(
        NSSlider::alloc(mtm),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(300.0, 24.0)),
    );
    s.setMinValue(min);
    s.setMaxValue(max);
    s.setDoubleValue(val);
    s.setContinuous(true);
    s
}

fn make_font_popup(mtm: MainThreadMarker, selected_id: &str) -> Retained<NSPopUpButton> {
    let pop = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(360.0, 28.0)),
        false,
    );
    for (_, label) in FONT_CHOICES {
        pop.addItemWithTitle(&NSString::from_str(label));
    }
    let idx = FONT_CHOICES
        .iter()
        .position(|(id, _)| *id == selected_id)
        .unwrap_or(0);
    pop.selectItemAtIndex(idx as isize);
    pop
}

fn make_text_input(mtm: MainThreadMarker, value: &str, placeholder: &str) -> Retained<NSTextField> {
    let tf = NSTextField::initWithFrame(
        NSTextField::alloc(mtm),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(240.0, 24.0)),
    );
    tf.setEditable(true);
    tf.setSelectable(true);
    tf.setBezeled(true);
    tf.setDrawsBackground(true);
    tf.setStringValue(&NSString::from_str(value));
    tf.setPlaceholderString(Some(&NSString::from_str(placeholder)));
    tf.setFont(Some(&NSFont::systemFontOfSize(12.5)));
    tf
}

fn make_record_format_popup(mtm: MainThreadMarker, selected: &str) -> Retained<NSPopUpButton> {
    let pop = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(190.0, 28.0)),
        false,
    );
    for (_, label) in RECORD_FILE_FORMATS {
        pop.addItemWithTitle(&NSString::from_str(label));
    }
    let idx = RECORD_FILE_FORMATS
        .iter()
        .position(|(code, _)| *code == selected)
        .unwrap_or(0);
    pop.selectItemAtIndex(idx as isize);
    pop
}

fn make_datetime_preset_popup(
    mtm: MainThreadMarker,
    current: &str,
    l: UiLang,
) -> Retained<NSPopUpButton> {
    let pop = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(200.0, 28.0)),
        false,
    );
    for pat in RECORD_DATETIME_PRESETS {
        pop.addItemWithTitle(&NSString::from_str(pat));
    }
    pop.addItemWithTitle(&NSString::from_str(tr(l, "사용자 지정", "カスタム", "Custom")));
    let idx = RECORD_DATETIME_PRESETS
        .iter()
        .position(|pat| *pat == current)
        .unwrap_or(RECORD_DATETIME_PRESETS.len());
    pop.selectItemAtIndex(idx as isize);
    pop
}

fn event_to_accelerator(event: &NSEvent) -> Option<String> {
    let mods = event.modifierFlags();
    let mut parts: Vec<String> = Vec::new();
    if mods.contains(NSEventModifierFlags::Command) {
        parts.push("CmdOrCtrl".to_owned());
    }
    if mods.contains(NSEventModifierFlags::Control) {
        parts.push("Ctrl".to_owned());
    }
    if mods.contains(NSEventModifierFlags::Option) {
        parts.push("Alt".to_owned());
    }
    if mods.contains(NSEventModifierFlags::Shift) {
        parts.push("Shift".to_owned());
    }
    if parts.is_empty() {
        return None;
    }

    let chars = event.charactersIgnoringModifiers()?.to_string();
    let key = chars.trim().to_ascii_uppercase();
    if key.len() == 1 {
        let ch = key.chars().next()?;
        if ch.is_ascii_alphanumeric() || matches!(ch, ',' | '.' | '/' | '-' | '=' | '[' | ']') {
            parts.push(ch.to_string());
            return Some(parts.join("+"));
        }
    }
    None
}
