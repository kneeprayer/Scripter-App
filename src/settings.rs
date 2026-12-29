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
    UiLang, audio_source_long_label, bg_preset_label, loopback_device_display,
    position_preset_label, system_ui_lang_option_label, tr,
};
use crate::macos_helpers::{hex_from_ns_color, ns_color_hex, selected_screen_frame};
use crate::prefs::{BG_PRESETS, FONT_CHOICES, format_shortcut_display};

const WIN_W: f64 = 780.0;
const WIN_H: f64 = 560.0;
const SIDEBAR_W: f64 = 190.0;

fn tab_titles(lang: UiLang) -> [&'static str; 6] {
    [
        tr(lang, "장치 · 모델", "機器・モデル", "Devices & Models"),
        tr(lang, "디자인", "デザイン", "Design"),
        tr(lang, "자막 영역", "字幕エリア", "Caption Area"),
        tr(lang, "녹취록", "文字起こし", "Transcript"),
        tr(lang, "단축키", "ショートカット", "Shortcuts"),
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

type ControlCallback = Box<dyn Fn(&NSObject)>;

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
            let tag: isize = unsafe { msg_send![sender, tag] };
            let cbs = self.ivars().callbacks.borrow();
            if tag >= 0
                && let Some(cb) = cbs.get(tag as usize)
            {
                cb(sender);
            }
        }
    }
);

impl SettingsActionHub {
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
            cbs.push(Box::new(f));
            idx
        };
        ctrl.setTag(idx);
        unsafe {
            ctrl.setTarget(Some(self));
            ctrl.setAction(Some(sel!(onControl:)));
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
    on_tab_change: Rc<RefCell<Option<Box<dyn Fn()>>>>,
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
        let on_tab_change: Rc<RefCell<Option<Box<dyn Fn()>>>> = Rc::new(RefCell::new(None));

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
        *self.on_tab_change.borrow_mut() = Some(Box::new(cb));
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

    pub fn rebuild(&self, state: &AppState) {
        clear_subviews(&self.sidebar_view);
        clear_subviews(&self.detail_view);
        self.hub.clear();

        let l = UiLang::resolve(&state.prefs.ui_lang);
        self.window
            .setTitle(&NSString::from_str(tr(l, "Scripter 설정", "Scripter 設定", "Scripter Settings")));

        let current_tab = *self.active_tab.borrow();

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
                if let Some(ref cb) = *rebuild_rc.borrow() {
                    cb();
                }
            });
            self.sidebar_view.addSubview(&btn);
        }

        // Right detail pane
        match current_tab {
            0 => self.build_tab_devices(state, l),
            1 => self.build_tab_design(state, l),
            2 => self.build_tab_layout(state, l),
            3 => self.build_tab_record(state, l),
            4 => self.build_tab_shortcuts(state, l),
            _ => self.build_tab_reset(l),
        }
    }

    fn build_tab_devices(&self, st: &AppState, l: UiLang) {
        self.add_heading(tr(l, "장치 · 모델", "機器・モデル", "Devices & Models"), 16.0);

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

        // 4. STT model popup
        self.add_field_label(tr(l, "음성인식 모델", "音声認識モデル", "Speech Recognition Model"), 280.0);
        let stt_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 300.0), CGSize::new(450.0, 28.0)),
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
        self.detail_view.addSubview(&stt_pop);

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
        hint.setFrame(CGRect::new(CGPoint::new(24.0, 332.0), CGSize::new(535.0, 18.0)));
        self.detail_view.addSubview(&hint);

        // 5. LLM translation model popup
        self.add_field_label(tr(l, "번역 모델 (로컬 MLX 직접 호출)", "翻訳モデル (ローカルMLX直接実行)", "Translation Model (Direct Local MLX)"), 360.0);
        let llm_pop = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            CGRect::new(CGPoint::new(24.0, 380.0), CGSize::new(450.0, 28.0)),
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
        self.detail_view.addSubview(&llm_pop);

        let refresh = make_push_button(self.mtm, tr(l, "장치 · 모델 새로고침", "機器・モデルを更新", "Refresh Devices & Models"));
        refresh.setFrame(CGRect::new(CGPoint::new(24.0, 424.0), CGSize::new(190.0, 30.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&refresh, move |_| act(AppAction::RefreshModels));
        self.detail_view.addSubview(&refresh);
    }

    fn build_tab_design(&self, st: &AppState, l: UiLang) {
        let pane_w = WIN_W - SIDEBAR_W;
        let doc_h = 840.0;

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

        scroll.setDocumentView(Some(&doc));
        self.detail_view.addSubview(&scroll);
    }

    fn build_tab_layout(&self, _st: &AppState, l: UiLang) {
        self.add_heading(tr(l, "자막 영역", "字幕エリア", "Caption Area"), 20.0);
        self.add_field_label(tr(l, "자막 위치 테마", "字幕配置プリセット", "Caption Position Presets"), 62.0);

        let presets = ["bottom", "top", "center", "left", "right"];
        for (i, key) in presets.iter().enumerate() {
            let btn = make_push_button(self.mtm, position_preset_label(l, key));
            btn.setFrame(CGRect::new(
                CGPoint::new(24.0 + i as f64 * 96.0, 88.0),
                CGSize::new(88.0, 30.0),
            ));
            let act = Rc::clone(&self.on_action);
            let k = (*key).to_owned();
            self.hub
                .bind(&btn, move |_| act(AppAction::ApplyPositionPreset(k.clone())));
            self.detail_view.addSubview(&btn);
        }

        let edit_btn = make_push_button(
            self.mtm,
            tr(l, "사각형 직접 편집 시작 (⌘⇧E)", "枠を直接編集 (⌘⇧E)", "Edit Caption Boxes (⌘⇧E)"),
        );
        edit_btn.setFrame(CGRect::new(CGPoint::new(24.0, 144.0), CGSize::new(240.0, 32.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&edit_btn, move |_| {
            act(AppAction::CloseSettings);
            act(AppAction::ToggleEditLayout);
        });
        self.detail_view.addSubview(&edit_btn);

        let reset_btn = make_push_button(
            self.mtm,
            tr(l, "하단 20% 기본 위치로 초기화", "下部20%の初期位置に戻す", "Reset to Bottom 20%"),
        );
        reset_btn.setFrame(CGRect::new(CGPoint::new(278.0, 144.0), CGSize::new(220.0, 32.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&reset_btn, move |_| act(AppAction::ResetLayout));
        self.detail_view.addSubview(&reset_btn);
    }

    fn build_tab_record(&self, st: &AppState, l: UiLang) {
        self.add_heading(tr(l, "녹취록 (Markdown 저장)", "文字起こし (Markdown保存)", "Transcript (Markdown)"), 20.0);

        let rec_chk = make_checkbox(
            self.mtm,
            tr(l, "녹취록 작성 켜기", "文字起こし記録を有効にする", "Enable Transcript Recording"),
            st.prefs.record_enabled,
        );
        rec_chk.setFrame(CGRect::new(CGPoint::new(24.0, 62.0), CGSize::new(280.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&rec_chk, move |_| act(AppAction::ToggleRecord));
        self.detail_view.addSubview(&rec_chk);

        let tr_chk = make_checkbox(
            self.mtm,
            tr(l, "번역 자막도 함께 기록하기", "翻訳字幕も一緒に記録する", "Include Translation in Transcript"),
            st.prefs.record_translation,
        );
        tr_chk.setFrame(CGRect::new(CGPoint::new(24.0, 96.0), CGSize::new(300.0, 24.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&tr_chk, move |sender| {
            let state: isize = unsafe { msg_send![sender, state] };
            act(AppAction::SetRecordTranslation(state == NSControlStateValueOn));
        });
        self.detail_view.addSubview(&tr_chk);

        self.add_field_label(tr(l, "저장 폴더", "保存先フォルダ", "Save Folder"), 140.0);
        let dir_lbl = make_label(self.mtm, &st.prefs.record_dir, 12.5, false, false);
        dir_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 166.0), CGSize::new(520.0, 22.0)));
        self.detail_view.addSubview(&dir_lbl);

        let pick_btn = make_push_button(self.mtm, tr(l, "폴더 선택...", "フォルダを選択...", "Choose Folder..."));
        pick_btn.setFrame(CGRect::new(CGPoint::new(24.0, 198.0), CGSize::new(145.0, 30.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&pick_btn, move |_| act(AppAction::PickRecordDir));
        self.detail_view.addSubview(&pick_btn);

        let reset_btn = make_push_button(self.mtm, tr(l, "Downloads로 초기화", "Downloads に戻す", "Reset to Downloads"));
        reset_btn.setFrame(CGRect::new(CGPoint::new(182.0, 198.0), CGSize::new(175.0, 30.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&reset_btn, move |_| act(AppAction::ResetRecordDir));
        self.detail_view.addSubview(&reset_btn);

        if !st.current_record_file.is_empty() {
            let prefix = tr(l, "현재 기록 파일", "現在の記録ファイル", "Current file");
            let cur = make_label(
                self.mtm,
                &format!("{prefix}: {}", st.current_record_file),
                11.5,
                false,
                true,
            );
            cur.setFrame(CGRect::new(CGPoint::new(24.0, 244.0), CGSize::new(530.0, 34.0)));
            self.detail_view.addSubview(&cur);
        }
    }

    fn build_tab_shortcuts(&self, st: &AppState, l: UiLang) {
        self.add_heading(tr(l, "전역 단축키", "グローバルショートカット", "Global Shortcuts"), 20.0);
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
        hint.setFrame(CGRect::new(CGPoint::new(24.0, 52.0), CGSize::new(530.0, 18.0)));
        self.detail_view.addSubview(&hint);

        let rows: [(&str, ShortcutField, &str); 7] = [
            (tr(l, "음성인식 켜기 / 끄기", "音声認識 開始 / 停止", "Toggle Speech Recognition"), ShortcutField::ToggleMic, &st.prefs.shortcuts.toggle_mic),
            (tr(l, "출력된 자막 지우기", "表示中の字幕を消去", "Clear Captions"), ShortcutField::Clear, &st.prefs.shortcuts.clear),
            (tr(l, "실시간 번역 켜기 / 끄기", "リアルタイム翻訳 オン / オフ", "Toggle Translation"), ShortcutField::ToggleTranslate, &st.prefs.shortcuts.toggle_translate),
            (tr(l, "자막 보이기 / 가리기", "字幕 表示 / 非表示", "Show / Hide Captions"), ShortcutField::ToggleHide, &st.prefs.shortcuts.toggle_hide),
            (tr(l, "녹취록 작성 켜기 / 끄기", "文字起こし記録 オン / オフ", "Toggle Transcript Recording"), ShortcutField::ToggleRecord, &st.prefs.shortcuts.toggle_record),
            (tr(l, "음성인식 언어 전환", "音声認識言語を切り替え", "Cycle Speech Language"), ShortcutField::CycleStt, &st.prefs.shortcuts.cycle_stt),
            (tr(l, "번역 언어 전환", "翻訳言語を切り替え", "Cycle Target Language"), ShortcutField::CycleTarget, &st.prefs.shortcuts.cycle_target),
        ];

        let active_rec = *self.recording_shortcut.borrow();
        let waiting_lbl = tr(l, "키 조합 입력 대기 중...", "キー入力待機中...", "Press key combination...");
        for (i, (label, field, accel)) in rows.iter().enumerate() {
            let y = 84.0 + i as f64 * 40.0;
            let lbl = make_label(self.mtm, label, 13.0, false, false);
            lbl.setFrame(CGRect::new(CGPoint::new(24.0, y + 5.0), CGSize::new(240.0, 20.0)));
            self.detail_view.addSubview(&lbl);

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
                if let Some(ref cb) = *rebuild_rc.borrow() {
                    cb();
                }
            });
            self.detail_view.addSubview(&btn);
        }

        let reset_btn = make_push_button(
            self.mtm,
            tr(l, "단축키 기본값으로 초기화", "ショートカットを初期化", "Reset Default Shortcuts"),
        );
        reset_btn.setFrame(CGRect::new(CGPoint::new(24.0, 384.0), CGSize::new(210.0, 30.0)));
        let act = Rc::clone(&self.on_action);
        self.hub.bind(&reset_btn, move |_| act(AppAction::ResetShortcuts));
        self.detail_view.addSubview(&reset_btn);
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
