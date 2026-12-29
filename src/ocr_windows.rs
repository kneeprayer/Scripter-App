//! Two independent native macOS AppKit floating windows for Screen OCR:
//! 1. `OcrCaptureWindow`: placed on the OCR capture monitor — interactive cyan selection rectangle
//!    in edit mode, subtle click-through corner guides (or hidden) during live capture.
//! 2. `OcrResultWindow`: placed on the OCR display monitor (can be a different monitor!) — shows
//!    translated OCR text (translation-only by default, optional source + translation) with its own
//!    drag/resize layout editor.

use std::cell::RefCell;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSAttributedStringNSExtendedStringDrawing, NSAttributedStringNSStringDrawing,
    NSBackingStoreType, NSBezierPath, NSColor, NSEvent, NSFont, NSTextAlignment, NSTrackingArea,
    NSTrackingAreaOptions, NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CGFloat, CGPoint, CGRect, CGSize};
use objc2_foundation::NSObjectProtocol;

use crate::app_state::AppAction;
use crate::i18n::{UiLang, position_preset_label, tr};
use crate::macos_helpers::{
    fit_text, make_attributed_string, ns_color_hex, ns_font, ns_font_bold, truncate_to_max_lines,
};
use crate::prefs::{BoxRectPct, OcrPrefs};

const FLOATING_WINDOW_LEVEL: isize = 3;
const EDIT_OVERLAY_LEVEL: isize = 100;
const EDIT_BADGE_W: f64 = 26.0;
const EDIT_BADGE_H: f64 = 26.0;
const BADGE_GAP: f64 = 4.0;
const CORNER_HOTZONE_W: f64 = 56.0;
const CORNER_HOTZONE_H: f64 = 44.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandleDir {
    NW,
    N,
    NE,
    E,
    SE,
    S,
    SW,
    W,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragMode {
    Move,
    Resize(HandleDir),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OcrBoxTarget {
    Capture,
    Display,
}

impl OcrBoxTarget {
    fn other(self) -> Self {
        match self {
            Self::Capture => Self::Display,
            Self::Display => Self::Capture,
        }
    }
}

struct ToolbarBtn {
    rect: CGRect,
    action: AppAction,
}

// ===========================================================================
// 1. OcrCaptureWindow (Monitor A: region selector + subtle corner guides,
//    and unified dual-box editor when capture & display share the same monitor)
// ===========================================================================

struct CaptureViewState {
    ocr: OcrPrefs,
    ui_lang: String,
    src_text: String,
    dst_text: String,
    editing: bool,
    unified_dual_edit: bool,
    front_box: OcrBoxTarget,
    drag: Option<(OcrBoxTarget, DragMode, CGPoint, BoxRectPct)>,
    buttons: Vec<ToolbarBtn>,
    on_action: Option<Rc<dyn Fn(AppAction)>>,
    on_capture_box_changed: Option<Rc<dyn Fn(BoxRectPct)>>,
    on_display_box_changed: Option<Rc<dyn Fn(BoxRectPct)>>,
}

impl Default for CaptureViewState {
    fn default() -> Self {
        Self {
            ocr: OcrPrefs::default(),
            ui_lang: String::new(),
            src_text: String::new(),
            dst_text: String::new(),
            editing: false,
            unified_dual_edit: false,
            front_box: OcrBoxTarget::Display,
            drag: None,
            buttons: Vec::new(),
            on_action: None,
            on_capture_box_changed: None,
            on_display_box_changed: None,
        }
    }
}

pub struct OcrCaptureViewIvars {
    inner: RefCell<CaptureViewState>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = OcrCaptureViewIvars]
    pub struct OcrCaptureView;

    unsafe impl NSObjectProtocol for OcrCaptureView {}

    impl OcrCaptureView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: CGRect) {
            let bounds = self.bounds();
            let mut st = self.ivars().inner.borrow_mut();

            NSColor::clearColor().setFill();
            NSBezierPath::fillRect(bounds);

            let rect = pct_to_rect(bounds, st.ocr.capture_box);
            let border_hex = if st.ocr.border_color.trim().is_empty() {
                "#06b6d4".to_owned()
            } else {
                st.ocr.border_color.clone()
            };
            let lang = UiLang::resolve(&st.ui_lang);

            if st.editing {
                // Dimmed scrim outside editable boxes so selections stand out clearly
                NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.22).setFill();
                NSBezierPath::fillRect(bounds);

                if st.unified_dual_edit {
                    let order = [st.front_box.other(), st.front_box];
                    for target in order {
                        match target {
                            OcrBoxTarget::Capture => {
                                draw_capture_box_editor(bounds, &st.ocr, &border_hex, lang);
                            }
                            OcrBoxTarget::Display => {
                                draw_result_box(
                                    bounds,
                                    &st.ocr,
                                    &st.src_text,
                                    &st.dst_text,
                                    lang,
                                    true,
                                );
                            }
                        }
                    }
                    st.buttons = draw_unified_ocr_toolbar(bounds, lang);
                } else {
                    draw_capture_box_editor(bounds, &st.ocr, &border_hex, lang);
                    st.buttons = draw_capture_toolbar(bounds, lang);
                }
            } else {
                st.buttons.clear();
                if st.ocr.enabled && st.ocr.show_capture_border && st.ocr.border_opacity > 0 {
                    // Sleek subtle L-shaped corner brackets using configured color & opacity
                    let alpha = (f64::from(st.ocr.border_opacity) / 100.0).clamp(0.0, 1.0);
                    draw_corner_brackets(rect, ns_color_hex(&border_hex, alpha));
                }
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let bounds = self.bounds();
            let mut clicked: Option<AppAction> = None;
            let mut need_redraw = false;

            {
                let mut st = self.ivars().inner.borrow_mut();
                if !st.editing {
                    return;
                }
                for b in &st.buttons {
                    if rect_contains(b.rect, pt) {
                        clicked = Some(b.action.clone());
                        break;
                    }
                }
                if clicked.is_none() {
                    if st.unified_dual_edit {
                        let order = [st.front_box, st.front_box.other()];
                        let box_for = |t: OcrBoxTarget, ocr: &OcrPrefs| match t {
                            OcrBoxTarget::Capture => ocr.capture_box,
                            OcrBoxTarget::Display => ocr.display_box,
                        };
                        let mut hit: Option<(OcrBoxTarget, DragMode, BoxRectPct)> = None;
                        // 1. Check resize handles of front box first, then back box
                        for t in order {
                            let bp = box_for(t, &st.ocr);
                            if let Some(dir) = hit_test_handles(pct_to_rect(bounds, bp), pt) {
                                hit = Some((t, DragMode::Resize(dir), bp));
                                break;
                            }
                        }
                        // 2. Check interior of front box first, then back box
                        if hit.is_none() {
                            for t in order {
                                let bp = box_for(t, &st.ocr);
                                if rect_contains(pct_to_rect(bounds, bp), pt) {
                                    hit = Some((t, DragMode::Move, bp));
                                    break;
                                }
                            }
                        }
                        if let Some((target, mode, start_box)) = hit {
                            st.front_box = target;
                            st.drag = Some((target, mode, pt, start_box));
                            need_redraw = true;
                        } else {
                            // Clicking outside both OCR areas & toolbar finishes editing
                            clicked = Some(AppAction::ExitOcrEdit);
                        }
                    } else {
                        let rect = pct_to_rect(bounds, st.ocr.capture_box);
                        if let Some(mode) = hit_test_single_box(rect, pt) {
                            st.drag = Some((OcrBoxTarget::Capture, mode, pt, st.ocr.capture_box));
                        } else {
                            // Clicking outside the capture area & toolbar finishes editing
                            clicked = Some(AppAction::ExitOcrEdit);
                        }
                    }
                }
            }

            if need_redraw {
                self.setNeedsDisplay(true);
            }
            if let Some(act) = clicked {
                let cb = self.ivars().inner.borrow().on_action.clone();
                if let Some(cb) = cb {
                    cb(act);
                }
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let bounds = self.bounds();
            if bounds.size.width <= 1.0 || bounds.size.height <= 1.0 {
                return;
            }
            let updated: Option<(OcrBoxTarget, BoxRectPct)> = {
                let mut st = self.ivars().inner.borrow_mut();
                let Some((target, mode, start_pt, start_box)) = st.drag else {
                    return;
                };
                let dx = (pt.x - start_pt.x) / bounds.size.width * 100.0;
                let dy = (pt.y - start_pt.y) / bounds.size.height * 100.0;
                let next = apply_single_drag(start_box, mode, dx, dy).clamp();
                match target {
                    OcrBoxTarget::Capture => st.ocr.capture_box = next,
                    OcrBoxTarget::Display => st.ocr.display_box = next,
                }
                Some((target, next))
            };
            self.setNeedsDisplay(true);
            if let Some((target, b)) = updated {
                let cb = {
                    let st = self.ivars().inner.borrow();
                    match target {
                        OcrBoxTarget::Capture => st.on_capture_box_changed.clone(),
                        OcrBoxTarget::Display => st.on_display_box_changed.clone(),
                    }
                };
                if let Some(cb) = cb {
                    cb(b);
                }
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.ivars().inner.borrow_mut().drag = None;
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            // Esc (53), Return (36), or Numpad Enter (76) exits edit mode
            let kc = event.keyCode();
            if kc == 53 || kc == 36 || kc == 76 {
                let cb = {
                    let st = self.ivars().inner.borrow();
                    if st.editing {
                        st.on_action.clone()
                    } else {
                        None
                    }
                };
                if let Some(cb) = cb {
                    cb(AppAction::ExitOcrEdit);
                }
            }
        }
    }
);

impl OcrCaptureView {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(OcrCaptureViewIvars {
            inner: RefCell::new(CaptureViewState::default()),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

// Tiny icon-only clickable button(s) at the top-right corner of any floating box.
// Appears ONLY when the mouse hovers in the top-right corner zone; 100% of the box interior stays click-through.
// When `copy_action` is Some (used on OCR Translation window), renders `[Copy] [Edit]` side-by-side.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BadgeHoverPart {
    None,
    Copy,
    Edit,
}

struct EditBadgeState {
    accent_color: String,
    copy_action: Option<AppAction>,
    edit_action: AppAction,
    hover_part: BadgeHoverPart,
    on_click: Option<Rc<dyn Fn(AppAction)>>,
}

pub struct OcrEditBadgeViewIvars {
    inner: RefCell<EditBadgeState>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = OcrEditBadgeViewIvars]
    pub struct OcrEditBadgeView;

    unsafe impl NSObjectProtocol for OcrEditBadgeView {}

    impl OcrEditBadgeView {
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
                let opts = NSTrackingAreaOptions::MouseEnteredAndExited
                    | NSTrackingAreaOptions::MouseMoved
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
            let accent_hex = if st.accent_color.trim().is_empty() {
                "#06b6d4"
            } else {
                st.accent_color.as_str()
            };

            NSColor::clearColor().setFill();
            NSBezierPath::fillRect(bounds);

            let has_copy = st.copy_action.is_some();
            if has_copy {
                let copy_rect = CGRect::new(
                    CGPoint::new(0.0, 0.0),
                    CGSize::new(EDIT_BADGE_W, EDIT_BADGE_H),
                );
                let edit_rect = CGRect::new(
                    CGPoint::new(EDIT_BADGE_W + BADGE_GAP, 0.0),
                    CGSize::new(EDIT_BADGE_W, EDIT_BADGE_H),
                );
                draw_badge_pill(copy_rect, accent_hex, st.hover_part == BadgeHoverPart::Copy);
                draw_copy_glyph(copy_rect);
                draw_badge_pill(edit_rect, accent_hex, st.hover_part == BadgeHoverPart::Edit);
                draw_edit_glyph(edit_rect);
            } else {
                draw_badge_pill(bounds, accent_hex, st.hover_part == BadgeHoverPart::Edit);
                draw_edit_glyph(bounds);
            }
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.update_hover_from_event(event);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.update_hover_from_event(event);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let mut st = self.ivars().inner.borrow_mut();
            if st.hover_part != BadgeHoverPart::None {
                st.hover_part = BadgeHoverPart::None;
                drop(st);
                self.setNeedsDisplay(true);
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let (cb, act) = {
                let st = self.ivars().inner.borrow();
                let chosen = if let Some(ref copy_act) = st.copy_action
                    && pt.x < EDIT_BADGE_W + BADGE_GAP * 0.5
                {
                    copy_act.clone()
                } else {
                    st.edit_action.clone()
                };
                (st.on_click.clone(), chosen)
            };
            if let Some(cb) = cb {
                cb(act);
            }
        }
    }
);

impl OcrEditBadgeView {
    fn new(
        mtm: MainThreadMarker,
        frame: CGRect,
        accent_hex: &str,
        copy_action: Option<AppAction>,
        edit_action: AppAction,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(OcrEditBadgeViewIvars {
            inner: RefCell::new(EditBadgeState {
                accent_color: accent_hex.to_owned(),
                copy_action,
                edit_action,
                hover_part: BadgeHoverPart::None,
                on_click: None,
            }),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn update_hover_from_event(&self, event: &NSEvent) {
        let pt = self.convertPoint_fromView(event.locationInWindow(), None);
        let changed = {
            let mut st = self.ivars().inner.borrow_mut();
            let next = if st.copy_action.is_some() {
                if pt.x < EDIT_BADGE_W + BADGE_GAP * 0.5 {
                    BadgeHoverPart::Copy
                } else {
                    BadgeHoverPart::Edit
                }
            } else {
                BadgeHoverPart::Edit
            };
            if st.hover_part != next {
                st.hover_part = next;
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

fn draw_badge_pill(rect: CGRect, accent_hex: &str, hovered: bool) {
    let inset = CGRect::new(
        CGPoint::new(rect.origin.x + 1.5, rect.origin.y + 1.5),
        CGSize::new(rect.size.width - 3.0, rect.size.height - 3.0),
    );
    let pill = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(inset, 7.0, 7.0);
    if hovered {
        ns_color_hex(accent_hex, 0.92).setFill();
    } else {
        NSColor::colorWithSRGBRed_green_blue_alpha(0.05, 0.08, 0.12, 0.72).setFill();
    }
    pill.fill();

    ns_color_hex(accent_hex, if hovered { 1.0 } else { 0.80 }).setStroke();
    pill.setLineWidth(1.2);
    pill.stroke();
}

fn draw_edit_glyph(rect: CGRect) {
    let font = NSFont::systemFontOfSize_weight(13.0, unsafe {
        objc2_app_kit::NSFontWeightSemibold
    });
    let attr = make_attributed_string("✎", &font, &NSColor::whiteColor(), NSTextAlignment::Center);
    attr.drawInRect(CGRect::new(
        CGPoint::new(rect.origin.x, rect.origin.y + 3.5),
        CGSize::new(rect.size.width, rect.size.height - 3.5),
    ));
}

/// Crisp vector clipboard copy icon (two overlapping rounded sheets) drawn natively via NSBezierPath.
fn draw_copy_glyph(rect: CGRect) {
    let ox = rect.origin.x;
    let oy = rect.origin.y;
    NSColor::whiteColor().setStroke();

    // Back sheet (top-left)
    let back = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
        CGRect::new(CGPoint::new(ox + 7.0, oy + 6.5), CGSize::new(8.5, 10.0)),
        1.8,
        1.8,
    );
    back.setLineWidth(1.4);
    back.stroke();

    // Front sheet (bottom-right) with subtle dark fill so overlapping edge reads cleanly
    let front_rect = CGRect::new(CGPoint::new(ox + 10.5, oy + 9.5), CGSize::new(8.5, 10.0));
    let front = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(front_rect, 1.8, 1.8);
    NSColor::colorWithSRGBRed_green_blue_alpha(0.08, 0.11, 0.16, 0.90).setFill();
    front.fill();
    NSColor::whiteColor().setStroke();
    front.setLineWidth(1.4);
    front.stroke();
}

/// Reusable top-right corner hover trigger (`✎`, or `[Copy] [✎]` when `new_with_copy` is used).
pub struct HoverEditBadge {
    window: Retained<NSWindow>,
    view: Retained<OcrEditBadgeView>,
    width: f64,
    visible: RefCell<bool>,
}

impl HoverEditBadge {
    pub fn new(mtm: MainThreadMarker, accent_hex: &str, action: AppAction) -> Self {
        Self::create(mtm, accent_hex, None, action)
    }

    pub fn new_with_copy(
        mtm: MainThreadMarker,
        accent_hex: &str,
        copy_action: AppAction,
        edit_action: AppAction,
    ) -> Self {
        Self::create(mtm, accent_hex, Some(copy_action), edit_action)
    }

    fn create(
        mtm: MainThreadMarker,
        accent_hex: &str,
        copy_action: Option<AppAction>,
        edit_action: AppAction,
    ) -> Self {
        let width = if copy_action.is_some() {
            EDIT_BADGE_W * 2.0 + BADGE_GAP
        } else {
            EDIT_BADGE_W
        };
        let badge_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, EDIT_BADGE_H));
        let window = make_overlay_window(mtm, badge_rect, "Scripter Edit Trigger");
        window.setLevel(FLOATING_WINDOW_LEVEL + 1);
        window.setIgnoresMouseEvents(false);
        let view = OcrEditBadgeView::new(mtm, badge_rect, accent_hex, copy_action, edit_action);
        window.setContentView(Some(&view));
        window.orderOut(None);
        Self {
            window,
            view,
            width,
            visible: RefCell::new(false),
        }
    }

    pub fn set_on_action(&self, on_action: Rc<dyn Fn(AppAction)>) {
        self.view.ivars().inner.borrow_mut().on_click = Some(on_action);
    }

    pub fn set_accent_color(&self, hex: &str) {
        let changed = {
            let mut st = self.view.ivars().inner.borrow_mut();
            if st.accent_color != hex {
                st.accent_color = hex.to_owned();
                true
            } else {
                false
            }
        };
        if changed && *self.visible.borrow() {
            self.view.setNeedsDisplay(true);
        }
    }

    /// Reveals the corner icon(s) ONLY when the pointer is hovering inside the top-right corner zone of `box_pct`.
    pub fn update_corner_hover(&self, enabled: bool, box_pct: BoxRectPct, screen_frame: CGRect) {
        if !enabled {
            self.hide();
            return;
        }
        let box_left = screen_frame.size.width * box_pct.left / 100.0;
        let box_top = screen_frame.size.height * box_pct.top / 100.0;
        let box_w = screen_frame.size.width * box_pct.width / 100.0;

        // Cocoa screen coordinates have bottom-left origin
        let tr_x = screen_frame.origin.x + box_left + box_w;
        let tr_y = screen_frame.origin.y + screen_frame.size.height - box_top;

        let max_x = screen_frame.origin.x + screen_frame.size.width - self.width;
        let badge_x = (tr_x - self.width).clamp(screen_frame.origin.x, max_x.max(screen_frame.origin.x));
        let max_y = screen_frame.origin.y + screen_frame.size.height - EDIT_BADGE_H;
        let badge_y = (tr_y - EDIT_BADGE_H).clamp(screen_frame.origin.y, max_y.max(screen_frame.origin.y));
        let badge_frame = CGRect::new(
            CGPoint::new(badge_x, badge_y),
            CGSize::new(self.width, EDIT_BADGE_H),
        );

        // Top-right corner hover hotzone (only hovering the upper-right corner triggers the icon(s))
        let base_hot_w = CORNER_HOTZONE_W.max(self.width + 18.0);
        let hot_w = base_hot_w.min(box_w.max(self.width + 10.0));
        let hotzone = CGRect::new(
            CGPoint::new(tr_x - hot_w, tr_y - CORNER_HOTZONE_H),
            CGSize::new(hot_w + 8.0, CORNER_HOTZONE_H + 8.0),
        );

        let mouse = NSEvent::mouseLocation();
        let hovering = rect_contains(hotzone, mouse) || rect_contains(badge_frame, mouse);
        if hovering {
            let cur_f = self.window.frame();
            let moved = (cur_f.origin.x - badge_frame.origin.x).abs() > 0.5
                || (cur_f.origin.y - badge_frame.origin.y).abs() > 0.5
                || (cur_f.size.width - self.width).abs() > 0.5;
            if moved || !*self.visible.borrow() {
                self.window.setFrame_display(badge_frame, true);
                self.view.setFrame(CGRect::new(
                    CGPoint::new(0.0, 0.0),
                    CGSize::new(self.width, EDIT_BADGE_H),
                ));
                self.view.setNeedsDisplay(true);
            }
            if !*self.visible.borrow() {
                *self.visible.borrow_mut() = true;
                self.window.orderFrontRegardless();
            }
        } else {
            self.hide();
        }
    }

    pub fn hide(&self) {
        if *self.visible.borrow() {
            *self.visible.borrow_mut() = false;
            self.view.ivars().inner.borrow_mut().hover_part = BadgeHoverPart::None;
            self.window.orderOut(None);
        }
    }
}

pub struct OcrCaptureWindow {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    pub view: Retained<OcrCaptureView>,
    edit_badge: HoverEditBadge,
}

impl OcrCaptureWindow {
    pub fn new(mtm: MainThreadMarker, screen_frame: CGRect) -> Self {
        let window = make_overlay_window(mtm, screen_frame, "Scripter OCR Capture");
        let view = OcrCaptureView::new(
            mtm,
            CGRect::new(CGPoint::new(0.0, 0.0), screen_frame.size),
        );
        window.setContentView(Some(&view));
        window.orderOut(None);

        let edit_badge = HoverEditBadge::new(mtm, "#06b6d4", AppAction::ToggleEditOcr);

        Self {
            mtm,
            window,
            view,
            edit_badge,
        }
    }

    pub fn set_callbacks(
        &self,
        on_action: impl Fn(AppAction) + 'static,
        on_capture_box_changed: impl Fn(BoxRectPct) + 'static,
        on_display_box_changed: impl Fn(BoxRectPct) + 'static,
    ) {
        let action_rc: Rc<dyn Fn(AppAction)> = Rc::new(on_action);
        {
            let mut st = self.view.ivars().inner.borrow_mut();
            st.on_action = Some(Rc::clone(&action_rc));
            st.on_capture_box_changed = Some(Rc::new(on_capture_box_changed));
            st.on_display_box_changed = Some(Rc::new(on_display_box_changed));
        }
        self.edit_badge.set_on_action(action_rc);
    }

    pub fn sync(
        &self,
        ocr: &OcrPrefs,
        ui_lang: &str,
        src_text: &str,
        dst_text: &str,
        editing: bool,
        unified_dual_edit: bool,
        screen_frame: CGRect,
    ) {
        {
            let mut st = self.view.ivars().inner.borrow_mut();
            st.ocr = ocr.clone();
            st.ui_lang = ui_lang.to_owned();
            st.src_text.clear();
            st.src_text.push_str(src_text);
            st.dst_text.clear();
            st.dst_text.push_str(dst_text);
            st.editing = editing;
            st.unified_dual_edit = editing && unified_dual_edit;
        }
        self.edit_badge.set_accent_color(&ocr.border_color);
        let show_border_win =
            editing || (ocr.enabled && ocr.show_capture_border && ocr.border_opacity > 0);
        if show_border_win {
            self.window.setFrame_display(screen_frame, true);
            self.view
                .setFrame(CGRect::new(CGPoint::new(0.0, 0.0), screen_frame.size));
            self.window.setLevel(if editing {
                EDIT_OVERLAY_LEVEL
            } else {
                FLOATING_WINDOW_LEVEL
            });
            self.window.setIgnoresMouseEvents(!editing);
            self.view.setNeedsDisplay(true);
            if editing {
                self.edit_badge.hide();
                self.window.makeKeyAndOrderFront(None);
                let _ = self.window.makeFirstResponder(Some(&self.view));
                let app = NSApplication::sharedApplication(self.mtm);
                #[allow(deprecated)]
                app.activateIgnoringOtherApps(true);
            } else {
                self.window.orderFrontRegardless();
            }
        } else {
            self.window.orderOut(None);
        }

        self.edit_badge
            .update_corner_hover(ocr.enabled && !editing, ocr.capture_box, screen_frame);
    }

    /// Shows the top-right `✎` edit icon ONLY while hovering the upper-right corner of the OCR capture area.
    pub fn update_hover(&self, ocr: &OcrPrefs, any_editing: bool, screen_frame: CGRect) {
        self.edit_badge
            .update_corner_hover(ocr.enabled && !any_editing, ocr.capture_box, screen_frame);
    }
}

// ===========================================================================
// 2. OcrResultWindow (Monitor B: independent floating translated text overlay)
// ===========================================================================

#[derive(Default)]
struct ResultViewState {
    ocr: OcrPrefs,
    ui_lang: String,
    src_text: String,
    dst_text: String,
    editing: bool,
    drag: Option<(DragMode, CGPoint, BoxRectPct)>,
    buttons: Vec<ToolbarBtn>,
    on_action: Option<Rc<dyn Fn(AppAction)>>,
    on_box_changed: Option<Rc<dyn Fn(BoxRectPct)>>,
}

pub struct OcrResultViewIvars {
    inner: RefCell<ResultViewState>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = OcrResultViewIvars]
    pub struct OcrResultView;

    unsafe impl NSObjectProtocol for OcrResultView {}

    impl OcrResultView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: CGRect) {
            let bounds = self.bounds();
            let mut st = self.ivars().inner.borrow_mut();

            NSColor::clearColor().setFill();
            NSBezierPath::fillRect(bounds);

            let lang = UiLang::resolve(&st.ui_lang);
            let has_content = !st.dst_text.trim().is_empty()
                || (st.ocr.show_source && !st.src_text.trim().is_empty());

            if st.editing || has_content {
                draw_result_box(bounds, &st.ocr, &st.src_text, &st.dst_text, lang, st.editing);
            }

            st.buttons.clear();
            if st.editing {
                st.buttons = draw_display_toolbar(bounds, lang);
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let bounds = self.bounds();
            let mut clicked: Option<AppAction> = None;

            {
                let mut st = self.ivars().inner.borrow_mut();
                if !st.editing {
                    return;
                }
                for b in &st.buttons {
                    if rect_contains(b.rect, pt) {
                        clicked = Some(b.action.clone());
                        break;
                    }
                }
                if clicked.is_none() {
                    let rect = pct_to_rect(bounds, st.ocr.display_box);
                    if let Some(mode) = hit_test_single_box(rect, pt) {
                        st.drag = Some((mode, pt, st.ocr.display_box));
                    } else {
                        // Clicking outside the OCR display area & toolbar finishes editing
                        clicked = Some(AppAction::ExitOcrEdit);
                    }
                }
            }

            if let Some(act) = clicked {
                let cb = self.ivars().inner.borrow().on_action.clone();
                if let Some(cb) = cb {
                    cb(act);
                }
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let bounds = self.bounds();
            if bounds.size.width <= 1.0 || bounds.size.height <= 1.0 {
                return;
            }
            let updated: Option<BoxRectPct> = {
                let mut st = self.ivars().inner.borrow_mut();
                let Some((mode, start_pt, start_box)) = st.drag else {
                    return;
                };
                let dx = (pt.x - start_pt.x) / bounds.size.width * 100.0;
                let dy = (pt.y - start_pt.y) / bounds.size.height * 100.0;
                let next = apply_single_drag(start_box, mode, dx, dy).clamp();
                st.ocr.display_box = next;
                Some(next)
            };
            self.setNeedsDisplay(true);
            if let Some(b) = updated {
                let cb = self.ivars().inner.borrow().on_box_changed.clone();
                if let Some(cb) = cb {
                    cb(b);
                }
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.ivars().inner.borrow_mut().drag = None;
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            // Esc (53), Return (36), or Numpad Enter (76) exits edit mode
            let kc = event.keyCode();
            if kc == 53 || kc == 36 || kc == 76 {
                let cb = {
                    let st = self.ivars().inner.borrow();
                    if st.editing {
                        st.on_action.clone()
                    } else {
                        None
                    }
                };
                if let Some(cb) = cb {
                    cb(AppAction::ExitOcrEdit);
                }
            }
        }
    }
);

impl OcrResultView {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(OcrResultViewIvars {
            inner: RefCell::new(ResultViewState::default()),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

pub struct OcrResultWindow {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    pub view: Retained<OcrResultView>,
    edit_badge: HoverEditBadge,
}

impl OcrResultWindow {
    pub fn new(mtm: MainThreadMarker, screen_frame: CGRect) -> Self {
        let window = make_overlay_window(mtm, screen_frame, "Scripter OCR Translation");
        let view = OcrResultView::new(
            mtm,
            CGRect::new(CGPoint::new(0.0, 0.0), screen_frame.size),
        );
        window.setContentView(Some(&view));
        window.orderOut(None);
        let edit_badge = HoverEditBadge::new_with_copy(
            mtm,
            "#a855f7",
            AppAction::CopyOcrTranslation,
            AppAction::ToggleEditOcr,
        );
        Self {
            mtm,
            window,
            view,
            edit_badge,
        }
    }

    pub fn set_callbacks(
        &self,
        on_action: impl Fn(AppAction) + 'static,
        on_box_changed: impl Fn(BoxRectPct) + 'static,
    ) {
        let action_rc: Rc<dyn Fn(AppAction)> = Rc::new(on_action);
        {
            let mut st = self.view.ivars().inner.borrow_mut();
            st.on_action = Some(Rc::clone(&action_rc));
            st.on_box_changed = Some(Rc::new(on_box_changed));
        }
        self.edit_badge.set_on_action(action_rc);
    }

    pub fn sync(
        &self,
        ocr: &OcrPrefs,
        ui_lang: &str,
        src_text: &str,
        dst_text: &str,
        editing: bool,
        suppress_for_unified_edit: bool,
        screen_frame: CGRect,
    ) {
        {
            let mut st = self.view.ivars().inner.borrow_mut();
            st.ocr = ocr.clone();
            st.ui_lang = ui_lang.to_owned();
            st.src_text.clear();
            st.src_text.push_str(src_text);
            st.dst_text.clear();
            st.dst_text.push_str(dst_text);
            st.editing = editing && !suppress_for_unified_edit;
        }
        if suppress_for_unified_edit {
            self.edit_badge.hide();
            self.window.orderOut(None);
            return;
        }
        let has_content = !dst_text.trim().is_empty()
            || (ocr.show_source && !src_text.trim().is_empty());
        let should_show = editing || (ocr.enabled && has_content);
        if should_show {
            self.window.setFrame_display(screen_frame, true);
            self.view
                .setFrame(CGRect::new(CGPoint::new(0.0, 0.0), screen_frame.size));
            self.window.setLevel(if editing {
                EDIT_OVERLAY_LEVEL
            } else {
                FLOATING_WINDOW_LEVEL
            });
            self.window.setIgnoresMouseEvents(!editing);
            self.view.setNeedsDisplay(true);
            if editing {
                self.edit_badge.hide();
                self.window.makeKeyAndOrderFront(None);
                let _ = self.window.makeFirstResponder(Some(&self.view));
                let app = NSApplication::sharedApplication(self.mtm);
                #[allow(deprecated)]
                app.activateIgnoringOtherApps(true);
            } else {
                self.window.orderFrontRegardless();
            }
        } else {
            self.window.orderOut(None);
        }
        self.edit_badge.update_corner_hover(
            ocr.enabled && !editing,
            ocr.display_box,
            screen_frame,
        );
    }

    /// Shows the top-right `✎` edit icon ONLY while hovering the upper-right corner of the OCR display area.
    pub fn update_hover(&self, ocr: &OcrPrefs, any_editing: bool, screen_frame: CGRect) {
        self.edit_badge
            .update_corner_hover(ocr.enabled && !any_editing, ocr.display_box, screen_frame);
    }
}

// ===========================================================================
// Shared drawing & geometry helpers
// ===========================================================================

define_class!(
    #[unsafe(super(NSWindow))]
    #[thread_kind = MainThreadOnly]
    pub struct KeyableOverlayWindow;

    unsafe impl NSObjectProtocol for KeyableOverlayWindow {}

    impl KeyableOverlayWindow {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }
    }
);

fn make_overlay_window(mtm: MainThreadMarker, frame: CGRect, title: &str) -> Retained<NSWindow> {
    let this = KeyableOverlayWindow::alloc(mtm).set_ivars(());
    let win: Retained<KeyableOverlayWindow> = unsafe {
        msg_send![
            super(this),
            initWithContentRect: frame,
            styleMask: NSWindowStyleMask::Borderless,
            backing: NSBackingStoreType::Buffered,
            defer: false
        ]
    };
    let window: Retained<NSWindow> = Retained::into_super(win);
    window.setTitle(&objc2_foundation::NSString::from_str(title));
    window.setOpaque(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    window.setHasShadow(false);
    window.setLevel(FLOATING_WINDOW_LEVEL);
    unsafe { window.setReleasedWhenClosed(false) };
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    window.setIgnoresMouseEvents(true);
    window
}

fn draw_shadowed_centered(
    text: &str,
    font: &NSFont,
    color: &NSColor,
    shadow_col: &NSColor,
    inset: CGRect,
) {
    if text.is_empty() {
        return;
    }
    let shadow_attr = make_attributed_string(text, font, shadow_col, NSTextAlignment::Center);
    let text_attr = make_attributed_string(text, font, color, NSTextAlignment::Center);
    let measured = text_attr.boundingRectWithSize_options_context(
        CGSize::new(inset.size.width, inset.size.height),
        objc2_app_kit::NSStringDrawingOptions::UsesLineFragmentOrigin
            | objc2_app_kit::NSStringDrawingOptions::UsesFontLeading,
        None,
    );
    let y = inset.origin.y + ((inset.size.height - measured.size.height) / 2.0).max(0.0);
    let draw_r = CGRect::new(CGPoint::new(inset.origin.x, y), inset.size);
    let shadow_r = CGRect::new(
        CGPoint::new(draw_r.origin.x + 1.5, draw_r.origin.y + 1.5),
        draw_r.size,
    );
    shadow_attr.drawInRect(shadow_r);
    text_attr.drawInRect(draw_r);
}

pub fn draw_corner_brackets(r: CGRect, color: Retained<NSColor>) {
    let len = 18.0_f64.min(r.size.width * 0.25).min(r.size.height * 0.35);
    let l = r.origin.x;
    let right = r.origin.x + r.size.width;
    let t = r.origin.y;
    let b = r.origin.y + r.size.height;

    let path = NSBezierPath::bezierPath();
    path.setLineWidth(2.4);
    // Top-left
    path.moveToPoint(CGPoint::new(l, t + len));
    path.lineToPoint(CGPoint::new(l, t));
    path.lineToPoint(CGPoint::new(l + len, t));
    // Top-right
    path.moveToPoint(CGPoint::new(right - len, t));
    path.lineToPoint(CGPoint::new(right, t));
    path.lineToPoint(CGPoint::new(right, t + len));
    // Bottom-right
    path.moveToPoint(CGPoint::new(right, b - len));
    path.lineToPoint(CGPoint::new(right, b));
    path.lineToPoint(CGPoint::new(right - len, b));
    // Bottom-left
    path.moveToPoint(CGPoint::new(l + len, b));
    path.lineToPoint(CGPoint::new(l, b));
    path.lineToPoint(CGPoint::new(l, b - len));

    color.setStroke();
    path.stroke();
}

fn draw_capture_box_editor(bounds: CGRect, ocr: &OcrPrefs, border_hex: &str, lang: UiLang) {
    let rect = pct_to_rect(bounds, ocr.capture_box);
    let cyan = ns_color_hex(border_hex, 0.95);

    NSColor::colorWithSRGBRed_green_blue_alpha(0.02, 0.71, 0.83, 0.10).setFill();
    let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, 8.0, 8.0);
    p.fill();

    cyan.setStroke();
    p.setLineWidth(2.4);
    let dash: [CGFloat; 2] = [7.0, 4.0];
    unsafe {
        p.setLineDash_count_phase(dash.as_ptr(), 2, 0.0);
    }
    p.stroke();

    let tag_rect = CGRect::new(
        CGPoint::new(rect.origin.x + 6.0, (rect.origin.y - 24.0).max(4.0)),
        CGSize::new(150.0, 20.0),
    );
    let tp = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(tag_rect, 6.0, 6.0);
    cyan.setFill();
    tp.fill();
    let tag_txt = tr(lang, "OCR 캡쳐 영역", "OCRキャプチャ領域", "OCR Capture Area");
    let attr = make_attributed_string(
        tag_txt,
        &ns_font_bold(11.0),
        &NSColor::whiteColor(),
        NSTextAlignment::Center,
    );
    attr.drawInRect(CGRect::new(
        CGPoint::new(tag_rect.origin.x, tag_rect.origin.y + 3.0),
        tag_rect.size,
    ));

    for (_, hr) in handle_rects(rect) {
        let hp = NSBezierPath::bezierPathWithOvalInRect(hr);
        NSColor::whiteColor().setFill();
        hp.fill();
        cyan.setStroke();
        hp.setLineWidth(2.0);
        hp.stroke();
    }
}

fn draw_result_box(
    bounds: CGRect,
    ocr: &OcrPrefs,
    src_text: &str,
    dst_text: &str,
    lang: UiLang,
    editing: bool,
) {
    let rect = pct_to_rect(bounds, ocr.display_box);
    let accent = ns_color_hex("#a855f7", 0.95);

    let alpha = if editing {
        (f64::from(ocr.bg_opacity) / 100.0).max(0.45)
    } else {
        f64::from(ocr.bg_opacity) / 100.0
    };
    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, 12.0, 12.0);
    if alpha > 0.001 {
        let bg_hex = if ocr.bg_color.trim().is_empty() {
            "#000000"
        } else {
            ocr.bg_color.as_str()
        };
        ns_color_hex(bg_hex, alpha).setFill();
        path.fill();
    }

    let inset = CGRect::new(
        CGPoint::new(rect.origin.x + 18.0, rect.origin.y + 10.0),
        CGSize::new(
            (rect.size.width - 36.0).max(40.0),
            (rect.size.height - 20.0).max(24.0),
        ),
    );

    let dst_display = if dst_text.trim().is_empty() {
        if editing {
            tr(
                lang,
                "OCR 번역 표시 영역 (드래그하여 이동 · 모서리로 크기 조절)",
                "OCR翻訳表示エリア（ドラッグで移動・角でサイズ変更）",
                "OCR Translation Area (Drag to move · Handles to resize)",
            )
        } else {
            ""
        }
    } else {
        dst_text
    };

    let max_lines = usize::from(ocr.max_lines.max(1));
    let fit_dst = |height: f64| {
        let size = f64::from(ocr.font_size);
        fit_text(dst_display, &ocr.font, size, inset.size.width, height, max_lines)
    };
    let shadow_col = NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.85);

    if ocr.show_source && (!src_text.trim().is_empty() || editing) {
        let src_display = if src_text.trim().is_empty() {
            tr(lang, "(원문 미리보기)", "(原文プレビュー)", "(Source preview)")
        } else {
            src_text
        };
        let src_size = (f64::from(ocr.font_size) * 0.72).max(12.0);
        let src_font = ns_font(&ocr.font, src_size);
        let src_col = NSColor::colorWithSRGBRed_green_blue_alpha(0.82, 0.86, 0.92, 0.92);
        let src_max_lines = (max_lines / 2).clamp(1, 3);
        let src_fitted =
            truncate_to_max_lines(src_display, &src_font, inset.size.width, src_max_lines);

        let src_attr =
            make_attributed_string(&src_fitted, &src_font, &src_col, NSTextAlignment::Center);
        let src_measured = src_attr.boundingRectWithSize_options_context(
            CGSize::new(inset.size.width, inset.size.height * 0.42),
            objc2_app_kit::NSStringDrawingOptions::UsesLineFragmentOrigin
                | objc2_app_kit::NSStringDrawingOptions::UsesFontLeading,
            None,
        );
        let src_h = src_measured.size.height.min(inset.size.height * 0.42);
        let src_rect = CGRect::new(
            CGPoint::new(inset.origin.x, inset.origin.y),
            CGSize::new(inset.size.width, src_h + 4.0),
        );
        src_attr.drawInRect(src_rect);

        let dst_area = CGRect::new(
            CGPoint::new(inset.origin.x, inset.origin.y + src_h + 8.0),
            CGSize::new(inset.size.width, (inset.size.height - src_h - 8.0).max(20.0)),
        );
        let (dst_font, dst_fitted) = fit_dst(dst_area.size.height);
        draw_shadowed_centered(
            &dst_fitted,
            &dst_font,
            &ns_color_hex(&ocr.text_color, 1.0),
            &shadow_col,
            dst_area,
        );
    } else {
        let (dst_font, dst_fitted) = fit_dst(inset.size.height);
        draw_shadowed_centered(
            &dst_fitted,
            &dst_font,
            &ns_color_hex(&ocr.text_color, 1.0),
            &shadow_col,
            inset,
        );
    }

    if editing {
        accent.setStroke();
        path.setLineWidth(2.2);
        let dash: [CGFloat; 2] = [6.0, 4.0];
        unsafe {
            path.setLineDash_count_phase(dash.as_ptr(), 2, 0.0);
        }
        path.stroke();

        let tag_rect = CGRect::new(
            CGPoint::new(rect.origin.x + 8.0, (rect.origin.y - 24.0).max(4.0)),
            CGSize::new(150.0, 20.0),
        );
        let tp = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(tag_rect, 6.0, 6.0);
        accent.setFill();
        tp.fill();
        let tag_txt = tr(lang, "OCR 번역 표시", "OCR翻訳表示", "OCR Display");
        let attr = make_attributed_string(
            tag_txt,
            &ns_font_bold(11.0),
            &NSColor::whiteColor(),
            NSTextAlignment::Center,
        );
        attr.drawInRect(CGRect::new(
            CGPoint::new(tag_rect.origin.x, tag_rect.origin.y + 3.0),
            tag_rect.size,
        ));

        for (_, hr) in handle_rects(rect) {
            let hp = NSBezierPath::bezierPathWithOvalInRect(hr);
            NSColor::whiteColor().setFill();
            hp.fill();
            accent.setStroke();
            hp.setLineWidth(2.0);
            hp.stroke();
        }
    }
}

fn draw_capture_toolbar(bounds: CGRect, lang: UiLang) -> Vec<ToolbarBtn> {
    let specs: [(&str, f64, bool, AppAction); 2] = [
        (
            tr(lang, "기본 영역 초기화", "初期領域にリセット", "Reset Area"),
            132.0,
            false,
            AppAction::ResetOcrCaptureBox,
        ),
        (
            tr(lang, "편집 완료 (Esc)", "編集完了 (Esc)", "Done (Esc)"),
            126.0,
            true,
            AppAction::ExitOcrEdit,
        ),
    ];
    draw_toolbar_pill(bounds, &specs, "#0891b2")
}

fn draw_unified_ocr_toolbar(bounds: CGRect, lang: UiLang) -> Vec<ToolbarBtn> {
    let specs: [(&str, f64, bool, AppAction); 7] = [
        (
            position_preset_label(lang, "bottom"),
            60.0,
            false,
            AppAction::ApplyOcrDisplayPreset("bottom".to_owned()),
        ),
        (
            position_preset_label(lang, "top"),
            54.0,
            false,
            AppAction::ApplyOcrDisplayPreset("top".to_owned()),
        ),
        (
            position_preset_label(lang, "center"),
            60.0,
            false,
            AppAction::ApplyOcrDisplayPreset("center".to_owned()),
        ),
        (
            position_preset_label(lang, "left"),
            56.0,
            false,
            AppAction::ApplyOcrDisplayPreset("left".to_owned()),
        ),
        (
            position_preset_label(lang, "right"),
            60.0,
            false,
            AppAction::ApplyOcrDisplayPreset("right".to_owned()),
        ),
        (
            tr(lang, "캡쳐 초기화", "枠リセット", "Reset Capture"),
            106.0,
            false,
            AppAction::ResetOcrCaptureBox,
        ),
        (
            tr(lang, "편집 완료 (Esc)", "編集完了 (Esc)", "Done (Esc)"),
            122.0,
            true,
            AppAction::ExitOcrEdit,
        ),
    ];
    draw_toolbar_pill(bounds, &specs, "#0891b2")
}

fn draw_display_toolbar(bounds: CGRect, lang: UiLang) -> Vec<ToolbarBtn> {
    let specs: [(&str, f64, bool, AppAction); 6] = [
        (
            position_preset_label(lang, "bottom"),
            64.0,
            false,
            AppAction::ApplyOcrDisplayPreset("bottom".to_owned()),
        ),
        (
            position_preset_label(lang, "top"),
            56.0,
            false,
            AppAction::ApplyOcrDisplayPreset("top".to_owned()),
        ),
        (
            position_preset_label(lang, "center"),
            64.0,
            false,
            AppAction::ApplyOcrDisplayPreset("center".to_owned()),
        ),
        (
            position_preset_label(lang, "left"),
            58.0,
            false,
            AppAction::ApplyOcrDisplayPreset("left".to_owned()),
        ),
        (
            position_preset_label(lang, "right"),
            64.0,
            false,
            AppAction::ApplyOcrDisplayPreset("right".to_owned()),
        ),
        (
            tr(lang, "편집 완료 (Esc)", "編集完了 (Esc)", "Done (Esc)"),
            126.0,
            true,
            AppAction::ExitOcrEdit,
        ),
    ];
    draw_toolbar_pill(bounds, &specs, "#7c3aed")
}

fn draw_toolbar_pill(
    bounds: CGRect,
    specs: &[(&str, f64, bool, AppAction)],
    accent_hex: &str,
) -> Vec<ToolbarBtn> {
    let gap = 8.0;
    let total_w: f64 = specs.iter().map(|s| s.1).sum::<f64>()
        + gap * (specs.len().saturating_sub(1) as f64)
        + 24.0;
    let bar_h = 44.0;
    let bar_x = (bounds.size.width - total_w) / 2.0;
    let bar_y = 44.0;

    let bar_rect = CGRect::new(CGPoint::new(bar_x, bar_y), CGSize::new(total_w, bar_h));
    let bar_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bar_rect, 12.0, 12.0);
    NSColor::colorWithSRGBRed_green_blue_alpha(0.08, 0.10, 0.15, 0.94).setFill();
    bar_path.fill();
    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.18).setStroke();
    bar_path.setLineWidth(1.0);
    bar_path.stroke();

    let font = NSFont::systemFontOfSize_weight(12.5, unsafe {
        objc2_app_kit::NSFontWeightSemibold
    });
    let mut cx = bar_x + 12.0;
    let mut out = Vec::with_capacity(specs.len());

    for (label, w, accent, action) in specs {
        let r = CGRect::new(CGPoint::new(cx, bar_y + 7.0), CGSize::new(*w, 30.0));
        let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(r, 7.0, 7.0);
        if *accent {
            ns_color_hex(accent_hex, 1.0).setFill();
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.12).setFill();
        }
        p.fill();
        let attr = make_attributed_string(label, &font, &NSColor::whiteColor(), NSTextAlignment::Center);
        attr.drawInRect(CGRect::new(
            CGPoint::new(r.origin.x, r.origin.y + 6.5),
            r.size,
        ));
        out.push(ToolbarBtn {
            rect: r,
            action: action.clone(),
        });
        cx += w + gap;
    }
    out
}

fn pct_to_rect(bounds: CGRect, r: BoxRectPct) -> CGRect {
    CGRect::new(
        CGPoint::new(
            bounds.size.width * r.left / 100.0,
            bounds.size.height * r.top / 100.0,
        ),
        CGSize::new(
            bounds.size.width * r.width / 100.0,
            bounds.size.height * r.height / 100.0,
        ),
    )
}

fn handle_rects(rect: CGRect) -> [(HandleDir, CGRect); 8] {
    let hs = 11.0;
    let half = hs / 2.0;
    let l = rect.origin.x;
    let r = rect.origin.x + rect.size.width;
    let cx = (l + r) / 2.0;
    let t = rect.origin.y;
    let b = rect.origin.y + rect.size.height;
    let cy = (t + b) / 2.0;
    let mk = |x: f64, y: f64| CGRect::new(CGPoint::new(x - half, y - half), CGSize::new(hs, hs));
    [
        (HandleDir::NW, mk(l, t)),
        (HandleDir::N, mk(cx, t)),
        (HandleDir::NE, mk(r, t)),
        (HandleDir::E, mk(r, cy)),
        (HandleDir::SE, mk(r, b)),
        (HandleDir::S, mk(cx, b)),
        (HandleDir::SW, mk(l, b)),
        (HandleDir::W, mk(l, cy)),
    ]
}

fn hit_test_handles(rect: CGRect, pt: CGPoint) -> Option<HandleDir> {
    for (dir, hr) in handle_rects(rect) {
        let expanded = CGRect::new(
            CGPoint::new(hr.origin.x - 4.0, hr.origin.y - 4.0),
            CGSize::new(hr.size.width + 8.0, hr.size.height + 8.0),
        );
        if rect_contains(expanded, pt) {
            return Some(dir);
        }
    }
    None
}

fn hit_test_single_box(rect: CGRect, pt: CGPoint) -> Option<DragMode> {
    if let Some(dir) = hit_test_handles(rect, pt) {
        return Some(DragMode::Resize(dir));
    }
    if rect_contains(rect, pt) {
        return Some(DragMode::Move);
    }
    None
}

fn rect_contains(r: CGRect, pt: CGPoint) -> bool {
    pt.x >= r.origin.x
        && pt.x <= r.origin.x + r.size.width
        && pt.y >= r.origin.y
        && pt.y <= r.origin.y + r.size.height
}

fn apply_single_drag(start: BoxRectPct, mode: DragMode, dx: f64, dy: f64) -> BoxRectPct {
    let mut b = start;
    match mode {
        DragMode::Move => {
            b.left += dx;
            b.top += dy;
        }
        DragMode::Resize(dir) => {
            let right = start.left + start.width;
            let bottom = start.top + start.height;
            match dir {
                HandleDir::NW => {
                    b.left = (start.left + dx).min(right - 12.0);
                    b.width = right - b.left;
                    b.top = (start.top + dy).min(bottom - 4.5);
                    b.height = bottom - b.top;
                }
                HandleDir::N => {
                    b.top = (start.top + dy).min(bottom - 4.5);
                    b.height = bottom - b.top;
                }
                HandleDir::NE => {
                    b.width = (start.width + dx).max(12.0);
                    b.top = (start.top + dy).min(bottom - 4.5);
                    b.height = bottom - b.top;
                }
                HandleDir::E => {
                    b.width = (start.width + dx).max(12.0);
                }
                HandleDir::SE => {
                    b.width = (start.width + dx).max(12.0);
                    b.height = (start.height + dy).max(4.5);
                }
                HandleDir::S => {
                    b.height = (start.height + dy).max(4.5);
                }
                HandleDir::SW => {
                    b.left = (start.left + dx).min(right - 12.0);
                    b.width = right - b.left;
                    b.height = (start.height + dy).max(4.5);
                }
                HandleDir::W => {
                    b.left = (start.left + dx).min(right - 12.0);
                    b.width = right - b.left;
                }
            }
        }
    }
    b
}
