//! Native macOS Status Bar icon (Bar Concept 1: Classic CC Box) + frosted-glass popover menu & submenu.

use std::cell::RefCell;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAttributedStringNSStringDrawing, NSBackingStoreType, NSBezierPath, NSColor, NSEvent,
    NSEventMask, NSFont, NSFontWeightMedium, NSFontWeightSemibold, NSPanel, NSScreen, NSScrollView,
    NSStatusBar, NSStatusItem, NSTextAlignment, NSTrackingArea, NSTrackingAreaOptions, NSView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSVariableStatusItemLength,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};

use crate::app_state::{AppAction, AppState};
use crate::autostart;
use crate::i18n::{
    UiLang, audio_source_label, loopback_device_display, stt_lang_label, target_lang_label, tr,
};
use crate::macos_helpers::{is_macos_dark_mode, make_attributed_string, ns_image_from_png_bytes};
use crate::prefs::format_shortcut_display;

const TRAY_DARK_IDLE: &[u8] = include_bytes!("../icons/tray/dark_idle.png");
const TRAY_DARK_LIVE: &[u8] = include_bytes!("../icons/tray/dark_live.png");
const TRAY_DARK_HIDDEN_IDLE: &[u8] = include_bytes!("../icons/tray/dark_hidden_idle.png");
const TRAY_DARK_HIDDEN_LIVE: &[u8] = include_bytes!("../icons/tray/dark_hidden_live.png");
const TRAY_LIGHT_IDLE: &[u8] = include_bytes!("../icons/tray/light_idle.png");
const TRAY_LIGHT_LIVE: &[u8] = include_bytes!("../icons/tray/light_live.png");
const TRAY_LIGHT_HIDDEN_IDLE: &[u8] = include_bytes!("../icons/tray/light_hidden_idle.png");
const TRAY_LIGHT_HIDDEN_LIVE: &[u8] = include_bytes!("../icons/tray/light_hidden_live.png");

const MAIN_MENU_W: f64 = 276.0;
const SUB_MENU_W: f64 = 296.0;
const ROW_H: f64 = 26.0;
const SEP_H: f64 = 9.0;
const HEADING_H: f64 = 20.0;
const PAD_V: f64 = 6.0;
const PAD_H: f64 = 6.0;
const POPOVER_LEVEL: isize = 101; // Above floating windows and status bar

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmenuKind {
    Stt,
    Ocr,
    Floating,
}

#[derive(Clone)]
pub enum MenuEntry {
    Item {
        label: String,
        checked: Option<bool>,
        shortcut: String,
        submenu: Option<SubmenuKind>,
        danger: bool,
        close_after: bool,
        action: AppAction,
    },
    Heading(String),
    Separator,
}

impl MenuEntry {
    fn height(&self) -> f64 {
        match self {
            MenuEntry::Item { .. } => ROW_H,
            MenuEntry::Heading(_) => HEADING_H,
            MenuEntry::Separator => SEP_H,
        }
    }
}

fn menu_total_height(entries: &[MenuEntry]) -> f64 {
    PAD_V * 2.0 + entries.iter().map(MenuEntry::height).sum::<f64>()
}

fn entry_y_range(entries: &[MenuEntry], target_idx: usize) -> (f64, f64) {
    let mut y = PAD_V;
    for (i, e) in entries.iter().enumerate() {
        let h = e.height();
        if i == target_idx {
            return (y, h);
        }
        y += h;
    }
    (PAD_V, ROW_H)
}

fn hit_entry_index(entries: &[MenuEntry], y: f64) -> Option<usize> {
    let mut cur = PAD_V;
    for (i, e) in entries.iter().enumerate() {
        let h = e.height();
        if y >= cur && y < cur + h {
            return matches!(e, MenuEntry::Item { .. }).then_some(i);
        }
        cur += h;
    }
    None
}

// ---------------------------------------------------------------------------
// MenuListView: custom flipped NSView drawing native macOS menu rows
// ---------------------------------------------------------------------------

struct MenuListState {
    entries: Vec<MenuEntry>,
    hovered_idx: Option<usize>,
    active_sub: Option<SubmenuKind>,
    sub_opens_left: bool,
    is_submenu: bool,
    on_click: Option<Rc<dyn Fn(AppAction, bool)>>,
    on_hover: Option<Rc<dyn Fn(Option<usize>, Option<SubmenuKind>, f64)>>,
}

pub struct MenuListViewIvars {
    inner: RefCell<MenuListState>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = MenuListViewIvars]
    pub struct MenuListView;

    unsafe impl NSObjectProtocol for MenuListView {}

    impl MenuListView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            unsafe {
                let areas = self.trackingAreas();
                for i in 0..areas.count() {
                    let a = areas.objectAtIndex(i);
                    self.removeTrackingArea(&a);
                }
                let opts = NSTrackingAreaOptions::MouseMoved
                    | NSTrackingAreaOptions::MouseEnteredAndExited
                    | NSTrackingAreaOptions::ActiveAlways
                    | NSTrackingAreaOptions::InVisibleRect;
                let area = NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    self.bounds(),
                    opts,
                    Some(self),
                    None,
                );
                self.addTrackingArea(&area);
                let _: () = msg_send![super(self), updateTrackingAreas];
            }
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: CGRect) {
            let bounds = self.bounds();
            let st = self.ivars().inner.borrow();

            let label_font = NSFont::systemFontOfSize_weight(13.0, unsafe { NSFontWeightMedium });
            let chk_font = NSFont::systemFontOfSize_weight(12.5, unsafe { NSFontWeightSemibold });
            let sc_font = NSFont::systemFontOfSize_weight(11.5, unsafe { NSFontWeightMedium });
            let heading_font =
                NSFont::systemFontOfSize_weight(11.0, unsafe { NSFontWeightSemibold });

            let mut y = PAD_V;
            for (idx, entry) in st.entries.iter().enumerate() {
                let h = entry.height();
                match entry {
                    MenuEntry::Separator => {
                        let line_rect = CGRect::new(
                            CGPoint::new(PAD_H + 10.0, y + h / 2.0),
                            CGSize::new(bounds.size.width - (PAD_H + 10.0) * 2.0, 1.0),
                        );
                        NSColor::separatorColor().setFill();
                        NSBezierPath::fillRect(line_rect);
                    }
                    MenuEntry::Heading(text) => {
                        let attr = make_attributed_string(
                            text,
                            &heading_font,
                            &NSColor::secondaryLabelColor(),
                            NSTextAlignment::Left,
                        );
                        attr.drawInRect(CGRect::new(
                            CGPoint::new(PAD_H + 22.0, y + 3.0),
                            CGSize::new(bounds.size.width - 32.0, h - 2.0),
                        ));
                    }
                    MenuEntry::Item {
                        label,
                        checked,
                        shortcut,
                        submenu,
                        danger,
                        ..
                    } => {
                        let is_hovered = st.hovered_idx == Some(idx)
                            || (!st.is_submenu && submenu.is_some() && *submenu == st.active_sub);

                        let row_rect = CGRect::new(
                            CGPoint::new(PAD_H, y),
                            CGSize::new(bounds.size.width - PAD_H * 2.0, h),
                        );
                        if is_hovered {
                            let bg = if *danger {
                                NSColor::systemRedColor()
                            } else {
                                NSColor::controlAccentColor()
                            };
                            bg.setFill();
                            let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                                row_rect, 5.5, 5.5,
                            );
                            p.fill();
                        }

                        let fg = if is_hovered {
                            NSColor::whiteColor()
                        } else {
                            NSColor::labelColor()
                        };
                        let muted = if is_hovered {
                            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.88)
                        } else {
                            NSColor::secondaryLabelColor()
                        };

                        // Checkmark column
                        if *checked == Some(true) {
                            let chk = make_attributed_string(
                                "✓",
                                &chk_font,
                                &fg,
                                NSTextAlignment::Center,
                            );
                            chk.drawInRect(CGRect::new(
                                CGPoint::new(row_rect.origin.x + 4.0, y + 4.0),
                                CGSize::new(16.0, h - 4.0),
                            ));
                        }

                        // Right-side chevron and shortcut
                        let mut right_edge = row_rect.origin.x + row_rect.size.width - 8.0;
                        if submenu.is_some() {
                            let ch = if st.sub_opens_left { "‹" } else { "›" };
                            let chev = make_attributed_string(
                                ch,
                                &chk_font,
                                &muted,
                                NSTextAlignment::Right,
                            );
                            chev.drawInRect(CGRect::new(
                                CGPoint::new(right_edge - 12.0, y + 3.5),
                                CGSize::new(12.0, h - 4.0),
                            ));
                            right_edge -= 14.0;
                        }
                        if !shortcut.is_empty() {
                            let sc = make_attributed_string(
                                shortcut,
                                &sc_font,
                                &muted,
                                NSTextAlignment::Right,
                            );
                            let sc_w = sc.size().width + 4.0;
                            sc.drawInRect(CGRect::new(
                                CGPoint::new(right_edge - sc_w, y + 5.0),
                                CGSize::new(sc_w, h - 5.0),
                            ));
                            right_edge -= sc_w + 6.0;
                        }

                        // Label
                        let lbl_x = row_rect.origin.x + 22.0;
                        let lbl_w = (right_edge - lbl_x).max(40.0);
                        let lbl = make_attributed_string(
                            label,
                            &label_font,
                            &fg,
                            NSTextAlignment::Left,
                        );
                        lbl.drawInRect(CGRect::new(
                            CGPoint::new(lbl_x, y + 4.0),
                            CGSize::new(lbl_w, h - 4.0),
                        ));
                    }
                }
                y += h;
            }
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let hover_update = {
                let mut st = self.ivars().inner.borrow_mut();
                let next_idx = hit_entry_index(&st.entries, pt.y);
                let changed = next_idx != st.hovered_idx;
                st.hovered_idx = next_idx;
                let sub = next_idx.and_then(|i| match &st.entries[i] {
                    MenuEntry::Item { submenu, .. } => *submenu,
                    _ => None,
                });
                let row_y = next_idx.map(|i| entry_y_range(&st.entries, i).0).unwrap_or(0.0);
                (changed, next_idx, sub, row_y)
            };
            if hover_update.0 {
                self.setNeedsDisplay(true);
            }
            let cb = self.ivars().inner.borrow().on_hover.clone();
            if let Some(cb) = cb {
                cb(hover_update.1, hover_update.2, hover_update.3);
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            {
                let mut st = self.ivars().inner.borrow_mut();
                if st.hovered_idx.is_none() {
                    return;
                }
                st.hovered_idx = None;
            }
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let clicked = {
                let st = self.ivars().inner.borrow();
                hit_entry_index(&st.entries, pt.y).and_then(|idx| match &st.entries[idx] {
                    MenuEntry::Item {
                        action,
                        close_after,
                        ..
                    } => Some((action.clone(), *close_after)),
                    _ => None,
                })
            };
            if let Some((action, close_after)) = clicked {
                let cb = self.ivars().inner.borrow().on_click.clone();
                if let Some(cb) = cb {
                    cb(action, close_after);
                }
            }
        }
    }
);

impl MenuListView {
    fn new(mtm: MainThreadMarker, frame: CGRect, is_submenu: bool) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(MenuListViewIvars {
            inner: RefCell::new(MenuListState {
                entries: Vec::new(),
                hovered_idx: None,
                active_sub: None,
                sub_opens_left: true,
                is_submenu,
                on_click: None,
                on_hover: None,
            }),
        });
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view
    }

    fn set_entries(&self, entries: Vec<MenuEntry>, active_sub: Option<SubmenuKind>, sub_opens_left: bool) {
        {
            let mut st = self.ivars().inner.borrow_mut();
            st.entries = entries;
            st.active_sub = active_sub;
            st.sub_opens_left = sub_opens_left;
            st.hovered_idx = None;
        }
        self.setNeedsDisplay(true);
    }

    fn set_active_sub(&self, active_sub: Option<SubmenuKind>) {
        let changed = {
            let mut st = self.ivars().inner.borrow_mut();
            if st.active_sub != active_sub {
                st.active_sub = active_sub;
                true
            } else {
                false
            }
        };
        if changed {
            self.setNeedsDisplay(true);
        }
    }
}

// ---------------------------------------------------------------------------
// TrayTarget: Objective-C target for NSStatusBarButton click
// ---------------------------------------------------------------------------

pub struct TrayTargetIvars {
    on_toggle: RefCell<Option<Rc<dyn Fn()>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = TrayTargetIvars]
    pub struct TrayClickTarget;

    unsafe impl NSObjectProtocol for TrayClickTarget {}

    impl TrayClickTarget {
        #[unsafe(method(handleStatusClick:))]
        fn handle_status_click(&self, _sender: Option<&NSObject>) {
            let cb = self.ivars().on_toggle.borrow().clone();
            if let Some(f) = cb {
                f();
            }
        }
    }
);

impl TrayClickTarget {
    fn new(mtm: MainThreadMarker, on_toggle: impl Fn() + 'static) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TrayTargetIvars {
            on_toggle: RefCell::new(Some(Rc::new(on_toggle))),
        });
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------
// Frosted-glass panel builder
// ---------------------------------------------------------------------------

fn make_glass_panel(
    mtm: MainThreadMarker,
    width: f64,
    height: f64,
    is_submenu: bool,
) -> (Retained<NSPanel>, Retained<MenuListView>, Option<Retained<NSScrollView>>) {
    let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, height));
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        rect,
        style,
        NSBackingStoreType::Buffered,
        false,
    );
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(true);
    panel.setLevel(POPOVER_LEVEL);
    panel.setHidesOnDeactivate(false);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Transient
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );

    let vfx = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), rect);
    vfx.setMaterial(NSVisualEffectMaterial::Menu);
    vfx.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    vfx.setState(NSVisualEffectState::Active);
    vfx.setWantsLayer(true);
    unsafe {
        if let Some(layer) = vfx.layer() {
            let _: () = msg_send![&*layer, setCornerRadius: 10.0_f64];
            let _: () = msg_send![&*layer, setMasksToBounds: true];
            let _: () = msg_send![&*layer, setBorderWidth: 0.75_f64];
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.16).CGColor();
            let _: () = msg_send![&*layer, setBorderColor: &*border];
        }
    }

    let list_view = MenuListView::new(mtm, rect, is_submenu);
    let scroll_opt = if is_submenu {
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect);
        scroll.setDrawsBackground(false);
        scroll.setHasVerticalScroller(true);
        scroll.setAutohidesScrollers(true);
        scroll.setDocumentView(Some(&list_view));
        vfx.addSubview(&scroll);
        Some(scroll)
    } else {
        vfx.addSubview(&list_view);
        None
    };
    panel.setContentView(Some(&vfx));
    (panel, list_view, scroll_opt)
}

// ---------------------------------------------------------------------------
// TrayController
// ---------------------------------------------------------------------------

pub struct TrayController {
    mtm: MainThreadMarker,
    status_item: Retained<NSStatusItem>,
    _click_target: Retained<TrayClickTarget>,
    main_panel: Retained<NSPanel>,
    main_view: Retained<MenuListView>,
    sub_panel: Retained<NSPanel>,
    sub_scroll: Option<Retained<NSScrollView>>,
    sub_view: Retained<MenuListView>,
    menu_open: RefCell<bool>,
    active_sub: RefCell<Option<SubmenuKind>>,
    sub_opens_left: RefCell<bool>,
    last_dark: RefCell<bool>,
    last_running: RefCell<bool>,
    last_hidden: RefCell<bool>,
    last_lang: RefCell<UiLang>,
    _global_monitor: RefCell<Option<Retained<AnyObject>>>,
    _local_monitor: RefCell<Option<Retained<AnyObject>>>,
}

impl TrayController {
    pub fn new(
        mtm: MainThreadMarker,
        on_toggle_menu: impl Fn() + 'static,
        on_action: impl Fn(AppAction, bool) + Clone + 'static,
        on_hover_main: impl Fn(Option<SubmenuKind>, f64) + 'static,
        on_dismiss: impl Fn() + Clone + 'static,
    ) -> Self {
        let bar = NSStatusBar::systemStatusBar();
        let status_item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let click_target = TrayClickTarget::new(mtm, on_toggle_menu);

        if let Some(btn) = status_item.button(mtm) {
            unsafe {
                btn.setTarget(Some(&click_target));
                btn.setAction(Some(sel!(handleStatusClick:)));
            }
        }

        let (main_panel, main_view, _) = make_glass_panel(mtm, MAIN_MENU_W, 360.0, false);
        let (sub_panel, sub_view, sub_scroll) = make_glass_panel(mtm, SUB_MENU_W, 240.0, true);

        let on_act_main = on_action.clone();
        main_view.ivars().inner.borrow_mut().on_click = Some(Rc::new(move |act, close| {
            on_act_main(act, close);
        }));
        main_view.ivars().inner.borrow_mut().on_hover = Some(Rc::new(move |_idx, sub, row_y| {
            on_hover_main(sub, row_y);
        }));

        sub_view.ivars().inner.borrow_mut().on_click = Some(Rc::new(move |act, close| {
            on_action(act, close);
        }));

        // Global + local click-outside / Esc monitors to dismiss popover menu reliably
        let dismiss_global = on_dismiss.clone();
        let g_block = block2::RcBlock::new(move |_ev: std::ptr::NonNull<NSEvent>| {
            dismiss_global();
        });
        let global_mon = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(
            NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown,
            &g_block,
        );

        let main_win_num = main_panel.windowNumber();
        let sub_win_num = sub_panel.windowNumber();
        let dismiss_local = on_dismiss;
        let l_block = block2::RcBlock::new(move |ev: std::ptr::NonNull<NSEvent>| -> *mut NSEvent {
            let e = unsafe { ev.as_ref() };
            let etype = e.r#type();
            if etype == objc2_app_kit::NSEventType::KeyDown && e.keyCode() == 53 {
                dismiss_local();
                return ev.as_ptr();
            }
            if etype == objc2_app_kit::NSEventType::LeftMouseDown
                || etype == objc2_app_kit::NSEventType::RightMouseDown
            {
                let wn = e.windowNumber();
                if wn != main_win_num && wn != sub_win_num {
                    dismiss_local();
                }
            }
            ev.as_ptr()
        });
        let local_mon = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::KeyDown,
                &l_block,
            )
        };

        let dark = is_macos_dark_mode(mtm);
        let ctrl = Self {
            mtm,
            status_item,
            _click_target: click_target,
            main_panel,
            main_view,
            sub_panel,
            sub_scroll,
            sub_view,
            menu_open: RefCell::new(false),
            active_sub: RefCell::new(None),
            sub_opens_left: RefCell::new(true),
            last_dark: RefCell::new(!dark), // force initial icon draw
            last_running: RefCell::new(false),
            last_hidden: RefCell::new(false),
            last_lang: RefCell::new(UiLang::Ko),
            _global_monitor: RefCell::new(global_mon),
            _local_monitor: RefCell::new(local_mon),
        };
        ctrl.sync_icon(false, false, UiLang::resolve("system"));
        ctrl
    }

    pub fn sync_icon(&self, running: bool, hidden: bool, lang: UiLang) {
        let dark = is_macos_dark_mode(self.mtm);
        if *self.last_dark.borrow() == dark
            && *self.last_running.borrow() == running
            && *self.last_hidden.borrow() == hidden
            && *self.last_lang.borrow() == lang
        {
            return;
        }
        *self.last_dark.borrow_mut() = dark;
        *self.last_running.borrow_mut() = running;
        *self.last_hidden.borrow_mut() = hidden;
        *self.last_lang.borrow_mut() = lang;

        let bytes = match (dark, running, hidden) {
            (true, false, false) => TRAY_DARK_IDLE,
            (true, true, false) => TRAY_DARK_LIVE,
            (true, false, true) => TRAY_DARK_HIDDEN_IDLE,
            (true, true, true) => TRAY_DARK_HIDDEN_LIVE,
            (false, false, false) => TRAY_LIGHT_IDLE,
            (false, true, false) => TRAY_LIGHT_LIVE,
            (false, false, true) => TRAY_LIGHT_HIDDEN_IDLE,
            (false, true, true) => TRAY_LIGHT_HIDDEN_LIVE,
        };

        if let Some(btn) = self.status_item.button(self.mtm) {
            if let Some(img) = ns_image_from_png_bytes(bytes, 19.0) {
                img.setTemplate(false);
                btn.setImage(Some(&img));
            }
            let tip = match (running, hidden) {
                (true, false) => tr(lang, "Scripter · 음성인식 실행 중", "Scripter · 音声認識実行中", "Scripter · Live Recognition"),
                (true, true) => tr(lang, "Scripter · 음성인식 중 (자막 가림)", "Scripter · 認識中（字幕非表示）", "Scripter · Live (Captions Hidden)"),
                (false, true) => tr(lang, "Scripter · 대기 중 (자막 가림)", "Scripter · 待機中（字幕非表示）", "Scripter · Idle (Captions Hidden)"),
                (false, false) => tr(lang, "Scripter · 대기 중", "Scripter · 待機中", "Scripter · Idle"),
            };
            btn.setToolTip(Some(&NSString::from_str(tip)));
        }
    }

    pub fn is_open(&self) -> bool {
        *self.menu_open.borrow()
    }

    pub fn close_menu(&self) {
        if !*self.menu_open.borrow() {
            return;
        }
        *self.menu_open.borrow_mut() = false;
        *self.active_sub.borrow_mut() = None;
        self.sub_panel.orderOut(None);
        self.main_panel.orderOut(None);
    }

    pub fn toggle_menu(&self, state: &AppState) {
        if *self.menu_open.borrow() {
            self.close_menu();
        } else {
            self.open_menu(state);
        }
    }

    pub fn open_menu(&self, state: &AppState) {
        let entries = build_main_entries(state);
        let h = menu_total_height(&entries);

        // Anchor directly below the status bar icon
        let (btn_frame, screen_frame) = self.status_button_geometry();
        let opens_left = btn_frame.origin.x + MAIN_MENU_W + SUB_MENU_W + 12.0
            > screen_frame.origin.x + screen_frame.size.width;
        *self.sub_opens_left.borrow_mut() = opens_left;

        let mut x = btn_frame.origin.x + btn_frame.size.width - MAIN_MENU_W;
        let min_x = screen_frame.origin.x + 8.0;
        let max_x = screen_frame.origin.x + screen_frame.size.width - MAIN_MENU_W - 8.0;
        x = x.clamp(min_x, max_x.max(min_x));
        let y = (btn_frame.origin.y - h - 4.0).max(screen_frame.origin.y + 8.0);

        let frame = CGRect::new(CGPoint::new(x, y), CGSize::new(MAIN_MENU_W, h));
        self.main_panel.setFrame_display(frame, true);
        let content_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(MAIN_MENU_W, h));
        if let Some(cv) = self.main_panel.contentView() {
            cv.setFrame(content_rect);
        }
        self.main_view.setFrame(content_rect);
        self.main_view.set_entries(entries, None, opens_left);

        *self.active_sub.borrow_mut() = None;
        *self.menu_open.borrow_mut() = true;
        self.sub_panel.orderOut(None);
        self.main_panel.orderFrontRegardless();
    }

    pub fn refresh_if_open(&self, state: &AppState) {
        if !*self.menu_open.borrow() {
            return;
        }
        let opens_left = *self.sub_opens_left.borrow();
        let active_sub = *self.active_sub.borrow();
        let entries = build_main_entries(state);
        let h = menu_total_height(&entries);
        let mut frame = self.main_panel.frame();
        let top = frame.origin.y + frame.size.height;
        frame.size.height = h;
        frame.origin.y = top - h;
        self.main_panel.setFrame_display(frame, true);
        let content_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(MAIN_MENU_W, h));
        if let Some(cv) = self.main_panel.contentView() {
            cv.setFrame(content_rect);
        }
        self.main_view.setFrame(content_rect);
        self.main_view.set_entries(entries, active_sub, opens_left);

        if let Some(sub_kind) = active_sub {
            self.refresh_submenu_content(sub_kind, state);
        }
    }

    pub fn open_submenu(&self, kind: Option<SubmenuKind>, row_y_from_top: f64, state: &AppState) {
        if !*self.menu_open.borrow() {
            return;
        }
        let Some(sub_kind) = kind else {
            // Keep open if pointer moved into submenu panel; otherwise close
            let mouse = NSEvent::mouseLocation();
            let sub_f = self.sub_panel.frame();
            if point_in_expanded_rect(mouse, sub_f, 10.0) {
                return;
            }
            *self.active_sub.borrow_mut() = None;
            self.main_view.set_active_sub(None);
            self.sub_panel.orderOut(None);
            return;
        };

        *self.active_sub.borrow_mut() = Some(sub_kind);
        self.main_view.set_active_sub(Some(sub_kind));

        let entries = build_sub_entries(sub_kind, state);
        let (_, screen_f) = self.status_button_geometry();
        let max_h = (screen_f.size.height - 64.0).max(320.0);
        let total_h = menu_total_height(&entries);
        let h = total_h.min(max_h);

        let main_f = self.main_panel.frame();
        let opens_left = *self.sub_opens_left.borrow();

        // Zero-gap placement adjacent to main menu (left or right depending on screen space)
        let sub_x = if opens_left {
            (main_f.origin.x - SUB_MENU_W - 2.0).max(screen_f.origin.x + 6.0)
        } else {
            (main_f.origin.x + main_f.size.width + 2.0)
                .min(screen_f.origin.x + screen_f.size.width - SUB_MENU_W - 6.0)
        };

        // Align top of submenu with the hovered row
        let row_top_screen_y = main_f.origin.y + main_f.size.height - row_y_from_top + PAD_V;
        let min_y = screen_f.origin.y + 8.0;
        let max_y = (screen_f.origin.y + screen_f.size.height - h - 28.0).max(min_y);
        let sub_y = (row_top_screen_y - h).clamp(min_y, max_y);

        let frame = CGRect::new(CGPoint::new(sub_x, sub_y), CGSize::new(SUB_MENU_W, h));
        self.sub_panel.setFrame_display(frame, true);
        let content_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(SUB_MENU_W, h));
        if let Some(cv) = self.sub_panel.contentView() {
            cv.setFrame(content_rect);
        }
        if let Some(ref scroll) = self.sub_scroll {
            scroll.setFrame(content_rect);
        }
        self.sub_view.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(SUB_MENU_W, total_h),
        ));
        self.sub_view.set_entries(entries, None, opens_left);
        self.sub_panel.orderFrontRegardless();
    }

    fn refresh_submenu_content(&self, kind: SubmenuKind, state: &AppState) {
        let entries = build_sub_entries(kind, state);
        let (_, screen_f) = self.status_button_geometry();
        let max_h = (screen_f.size.height - 64.0).max(320.0);
        let total_h = menu_total_height(&entries);
        let h = total_h.min(max_h);
        let mut f = self.sub_panel.frame();
        let top = f.origin.y + f.size.height;
        f.size.height = h;
        f.origin.y = top - h;
        self.sub_panel.setFrame_display(f, true);
        let content_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(SUB_MENU_W, h));
        if let Some(cv) = self.sub_panel.contentView() {
            cv.setFrame(content_rect);
        }
        if let Some(ref scroll) = self.sub_scroll {
            scroll.setFrame(content_rect);
        }
        self.sub_view.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(SUB_MENU_W, total_h),
        ));
        self.sub_view
            .set_entries(entries, None, *self.sub_opens_left.borrow());
    }

    fn status_button_geometry(&self) -> (CGRect, CGRect) {
        let fallback_screen = NSScreen::mainScreen(self.mtm)
            .map(|s| s.frame())
            .unwrap_or_else(|| CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1440.0, 900.0)));
        if let Some(btn) = self.status_item.button(self.mtm)
            && let Some(win) = btn.window()
        {
            let rect_in_win = btn.convertRect_toView(btn.bounds(), None);
            let rect_on_screen = win.convertRectToScreen(rect_in_win);
            let scr = win.screen().map(|s| s.frame()).unwrap_or(fallback_screen);
            return (rect_on_screen, scr);
        }
        let fake_btn = CGRect::new(
            CGPoint::new(fallback_screen.size.width - 120.0, fallback_screen.size.height - 24.0),
            CGSize::new(28.0, 22.0),
        );
        (fake_btn, fallback_screen)
    }
}

fn point_in_expanded_rect(pt: CGPoint, r: CGRect, pad: f64) -> bool {
    pt.x >= r.origin.x - pad
        && pt.x <= r.origin.x + r.size.width + pad
        && pt.y >= r.origin.y - pad
        && pt.y <= r.origin.y + r.size.height + pad
}

fn build_main_entries(st: &AppState) -> Vec<MenuEntry> {
    let sc = &st.prefs.shortcuts;
    let l = UiLang::resolve(&st.prefs.ui_lang);
    vec![
        MenuEntry::Item {
            label: tr(l, "음성인식", "音声認識", "Speech Recognition").to_owned(),
            checked: Some(st.running),
            shortcut: format_shortcut_display(&sc.toggle_mic),
            submenu: Some(SubmenuKind::Stt),
            danger: false,
            close_after: false,
            action: AppAction::ToggleMic,
        },
        MenuEntry::Item {
            label: tr(l, "화면 OCR 번역", "画面OCR翻訳", "Screen OCR Translate").to_owned(),
            checked: Some(st.prefs.ocr.enabled),
            shortcut: format_shortcut_display(&sc.toggle_ocr),
            submenu: Some(SubmenuKind::Ocr),
            danger: false,
            close_after: false,
            action: AppAction::ToggleOcr,
        },
        MenuEntry::Item {
            label: tr(l, "출력된 자막 지우기", "表示中の字幕を消去", "Clear Captions").to_owned(),
            checked: None,
            shortcut: format_shortcut_display(&sc.clear),
            submenu: None,
            danger: false,
            close_after: true,
            action: AppAction::ClearSubtitles,
        },
        MenuEntry::Separator,
        MenuEntry::Item {
            label: tr(
                l,
                "투명 플로팅 모드(전체화면)",
                "透明フローティング(全画面)",
                "Transparent Floating (Full)",
            )
            .to_owned(),
            checked: Some(st.prefs.floating),
            shortcut: format_shortcut_display(&sc.toggle_floating),
            submenu: Some(SubmenuKind::Floating),
            danger: false,
            close_after: false,
            action: AppAction::ToggleFloating,
        },
        MenuEntry::Item {
            label: tr(l, "항상 위 (Always on Top)", "常に手前に表示", "Always on Top").to_owned(),
            checked: Some(st.prefs.always_on_top),
            shortcut: String::new(),
            submenu: None,
            danger: false,
            close_after: false,
            action: AppAction::ToggleAlwaysOnTop,
        },
        MenuEntry::Separator,
        MenuEntry::Item {
            label: tr(l, "로그인 시 자동 시작", "ログイン時に自動起動", "Launch at Login").to_owned(),
            checked: Some(autostart::is_enabled()),
            shortcut: String::new(),
            submenu: None,
            danger: false,
            close_after: false,
            action: AppAction::ToggleAutostart,
        },
        MenuEntry::Item {
            label: tr(l, "설정", "設定", "Settings").to_owned(),
            checked: None,
            shortcut: "⌘,".to_owned(),
            submenu: None,
            danger: false,
            close_after: true,
            action: AppAction::OpenSettings,
        },
        MenuEntry::Separator,
        MenuEntry::Item {
            label: tr(l, "Scripter 종료", "Scripter を終了", "Quit Scripter").to_owned(),
            checked: None,
            shortcut: String::new(),
            submenu: None,
            danger: true,
            close_after: true,
            action: AppAction::Quit,
        },
    ]
}

fn build_sub_entries(kind: SubmenuKind, st: &AppState) -> Vec<MenuEntry> {
    let sc = &st.prefs.shortcuts;
    let l = UiLang::resolve(&st.prefs.ui_lang);
    match kind {
        SubmenuKind::Stt => {
            let mut v = vec![
                MenuEntry::Item {
                    label: tr(l, "번역", "翻訳", "Translation").to_owned(),
                    checked: Some(st.prefs.translate_enabled),
                    shortcut: format_shortcut_display(&sc.toggle_translate),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::ToggleTranslate,
                },
                MenuEntry::Item {
                    label: tr(l, "녹취록 작성", "文字起こし記録", "Record Transcript").to_owned(),
                    checked: Some(st.prefs.record_enabled),
                    shortcut: format_shortcut_display(&sc.toggle_record),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::ToggleRecord,
                },
                MenuEntry::Item {
                    label: tr(l, "자막 보이기", "字幕を表示", "Show Captions").to_owned(),
                    checked: Some(!st.prefs.hide_subtitles),
                    shortcut: format_shortcut_display(&sc.toggle_hide),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::ToggleHide,
                },
                MenuEntry::Item {
                    label: tr(l, "자막 영역 편집", "字幕エリアを編集", "Edit Caption Area").to_owned(),
                    checked: Some(st.editing_layout),
                    shortcut: "⌘⇧E".to_owned(),
                    submenu: None,
                    danger: false,
                    close_after: true,
                    action: AppAction::ToggleEditLayout,
                },
            ];
            if !st.monitors.is_empty() {
                v.push(MenuEntry::Separator);
                v.push(MenuEntry::Heading(
                    tr(l, "자막 표시 모니터", "字幕の表示モニター", "Caption Display").to_owned(),
                ));
                for m in &st.monitors {
                    v.push(MenuEntry::Item {
                        label: m.label.clone(),
                        checked: Some(st.prefs.selected_monitor == m.idx),
                        shortcut: String::new(),
                        submenu: None,
                        danger: false,
                        close_after: false,
                        action: AppAction::SetMonitor(m.idx),
                    });
                }
            }
            v.push(MenuEntry::Separator);
            v.push(MenuEntry::Heading(
                tr(l, "번역 언어", "翻訳先言語", "Target Language").to_owned(),
            ));
            for code in ["auto", "ko", "ja", "en"] {
                v.push(MenuEntry::Item {
                    label: target_lang_label(l, code).to_owned(),
                    checked: Some(st.prefs.target_lang == code),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::SetTargetLang(code.to_owned()),
                });
            }
            v.push(MenuEntry::Item {
                label: tr(l, "번역 언어 전환", "翻訳言語を切り替え", "Cycle Target Language").to_owned(),
                checked: None,
                shortcut: format_shortcut_display(&sc.cycle_target),
                submenu: None,
                danger: false,
                close_after: false,
                action: AppAction::CycleTarget,
            });
            v.push(MenuEntry::Separator);
            v.push(MenuEntry::Heading(
                tr(l, "입력 소스", "入力ソース", "Audio Source").to_owned(),
            ));
            for code in ["loopback", "both", "mic"] {
                v.push(MenuEntry::Item {
                    label: audio_source_label(l, code).to_owned(),
                    checked: Some(st.prefs.audio_source == code),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::SetAudioSource(code.to_owned()),
                });
            }
            v.push(MenuEntry::Separator);
            v.push(MenuEntry::Heading(
                tr(l, "루프백 장비", "ループバック機器", "Loopback Device").to_owned(),
            ));
            for dev in &st.loopback_devices {
                v.push(MenuEntry::Item {
                    label: loopback_device_display(l, &dev.id, &dev.label),
                    checked: Some(st.prefs.loopback_device == dev.id),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::SetLoopbackDevice(dev.id.clone()),
                });
            }
            v.push(MenuEntry::Separator);
            v.push(MenuEntry::Heading(
                tr(l, "음성인식 언어", "音声認識言語", "Recognition Language").to_owned(),
            ));
            for code in ["auto", "ko", "ja", "en"] {
                v.push(MenuEntry::Item {
                    label: stt_lang_label(l, code).to_owned(),
                    checked: Some(st.prefs.stt_lang == code),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::SetSttLang(code.to_owned()),
                });
            }
            v.push(MenuEntry::Item {
                label: tr(l, "언어 전환", "言語を切り替え", "Cycle Language").to_owned(),
                checked: None,
                shortcut: format_shortcut_display(&sc.cycle_stt),
                submenu: None,
                danger: false,
                close_after: false,
                action: AppAction::CycleStt,
            });
            v.push(MenuEntry::Separator);
            v.push(MenuEntry::Heading(
                tr(l, "마이크 장치", "マイク機器", "Microphone").to_owned(),
            ));
            v.push(MenuEntry::Item {
                label: tr(l, "기본 마이크", "デフォルトマイク", "Default Microphone").to_owned(),
                checked: Some(st.prefs.mic_name.is_empty()),
                shortcut: String::new(),
                submenu: None,
                danger: false,
                close_after: false,
                action: AppAction::SetMic(String::new()),
            });
            for mic in &st.mics {
                v.push(MenuEntry::Item {
                    label: mic.clone(),
                    checked: Some(st.prefs.mic_name == *mic),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::SetMic(mic.clone()),
                });
            }
            v
        }
        SubmenuKind::Ocr => {
            let ocr = &st.prefs.ocr;
            let mut v = vec![
                MenuEntry::Item {
                    label: tr(l, "OCR 영역 편집", "OCR領域を編集", "Edit OCR Areas").to_owned(),
                    checked: Some(st.editing_ocr),
                    shortcut: format_shortcut_display(&sc.edit_ocr_capture),
                    submenu: None,
                    danger: false,
                    close_after: true,
                    action: AppAction::ToggleEditOcr,
                },
                MenuEntry::Item {
                    label: tr(l, "캡쳐내용 기록", "キャプチャ内容記録", "Record OCR Captures").to_owned(),
                    checked: Some(ocr.record_enabled),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::ToggleOcrRecord,
                },
                MenuEntry::Item {
                    label: tr(l, "원문 함께 표시", "原文も一緒に表示", "Show Source Text").to_owned(),
                    checked: Some(ocr.show_source),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::ToggleOcrShowSource,
                },
                MenuEntry::Item {
                    label: tr(l, "캡쳐 영역 테두리 표시", "キャプチャ枠を表示", "Show Capture Frame").to_owned(),
                    checked: Some(ocr.show_capture_border),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::ToggleOcrCaptureBorder,
                },
            ];
            if !st.monitors.is_empty() {
                v.push(MenuEntry::Separator);
                v.push(MenuEntry::Heading(
                    tr(l, "캡쳐 모니터", "キャプチャモニター", "Capture Display").to_owned(),
                ));
                for m in &st.monitors {
                    v.push(MenuEntry::Item {
                        label: m.label.clone(),
                        checked: Some(ocr.capture_monitor == m.idx),
                        shortcut: String::new(),
                        submenu: None,
                        danger: false,
                        close_after: false,
                        action: AppAction::SetOcrCaptureMonitor(m.idx),
                    });
                }
                v.push(MenuEntry::Separator);
                v.push(MenuEntry::Heading(
                    tr(l, "번역 표시 모니터", "翻訳表示モニター", "Translation Display").to_owned(),
                ));
                for m in &st.monitors {
                    v.push(MenuEntry::Item {
                        label: m.label.clone(),
                        checked: Some(ocr.display_monitor == m.idx),
                        shortcut: String::new(),
                        submenu: None,
                        danger: false,
                        close_after: false,
                        action: AppAction::SetOcrDisplayMonitor(m.idx),
                    });
                }
            }
            v.push(MenuEntry::Separator);
            v.push(MenuEntry::Heading(
                tr(l, "OCR 언어", "OCR言語", "OCR Language").to_owned(),
            ));
            for code in ["auto", "en", "ja", "ko"] {
                v.push(MenuEntry::Item {
                    label: stt_lang_label(l, code).to_owned(),
                    checked: Some(ocr.ocr_lang == code),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::SetOcrLang(code.to_owned()),
                });
            }
            v.push(MenuEntry::Separator);
            v.push(MenuEntry::Heading(
                tr(l, "OCR 번역 언어", "OCR翻訳先言語", "OCR Target Language").to_owned(),
            ));
            for code in ["auto", "ko", "ja", "en"] {
                v.push(MenuEntry::Item {
                    label: target_lang_label(l, code).to_owned(),
                    checked: Some(ocr.target_lang == code),
                    shortcut: String::new(),
                    submenu: None,
                    danger: false,
                    close_after: false,
                    action: AppAction::SetOcrTargetLang(code.to_owned()),
                });
            }
            v
        }
        SubmenuKind::Floating => {
            let mut v = vec![MenuEntry::Item {
                label: tr(
                    l,
                    "플로팅 시 클릭 통과",
                    "フローティング時にクリック透過",
                    "Click-Through While Floating",
                )
                .to_owned(),
                checked: Some(st.prefs.click_through),
                shortcut: String::new(),
                submenu: None,
                danger: false,
                close_after: false,
                action: AppAction::ToggleClickThrough,
            }];
            if !st.monitors.is_empty() {
                v.push(MenuEntry::Separator);
                v.push(MenuEntry::Heading(
                    tr(l, "모니터 선택", "ディスプレイ選択", "Select Display").to_owned(),
                ));
                for m in &st.monitors {
                    v.push(MenuEntry::Item {
                        label: m.label.clone(),
                        checked: Some(st.prefs.selected_monitor == m.idx),
                        shortcut: String::new(),
                        submenu: None,
                        danger: false,
                        close_after: false,
                        action: AppAction::SetMonitor(m.idx),
                    });
                }
            }
            v
        }
    }
}
