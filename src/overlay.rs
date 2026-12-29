//! Native macOS AppKit transparent subtitle overlay & interactive box editor.

use std::cell::RefCell;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSAttributedStringNSExtendedStringDrawing, NSAttributedStringNSStringDrawing,
    NSBackingStoreType, NSBezierPath, NSColor, NSEvent, NSFont, NSTextAlignment, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CGFloat, CGPoint, CGRect, CGSize};
use objc2_foundation::NSObjectProtocol;

use crate::app_state::AppAction;
use crate::i18n::{UiLang, position_preset_label, tr};
use crate::macos_helpers::{make_attributed_string, ns_color_hex, ns_font, ns_font_bold};
use crate::ocr_windows::{HoverEditBadge, draw_corner_brackets};
use crate::prefs::{BoxRectPct, CaptionBoxes, Prefs};

const NORMAL_WINDOW_W: f64 = 1650.0;
const NORMAL_WINDOW_H: f64 = 1020.0;
const FLOATING_WINDOW_LEVEL: isize = 3; // kCGFloatingWindowLevel
const NORMAL_WINDOW_LEVEL: isize = 0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    Move(BoxKind),
    Resize(BoxKind, HandleDir),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoxKind {
    Src,
    Dst,
}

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

struct EditButtonRect {
    rect: CGRect,
    label: &'static str,
    accent: bool,
    action: AppAction,
}

#[derive(Default)]
struct OverlayViewState {
    prefs: Prefs,
    src_text: String,
    dst_text: String,
    running: bool,
    editing: bool,
    toast: Option<String>,
    drag: Option<(DragTarget, CGPoint, BoxRectPct)>,
    edit_buttons: Vec<EditButtonRect>,
    on_action: Option<Rc<dyn Fn(AppAction)>>,
    on_boxes_changed: Option<Rc<dyn Fn(CaptionBoxes)>>,
}

pub struct OverlayViewIvars {
    inner: RefCell<OverlayViewState>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = OverlayViewIvars]
    pub struct OverlayView;

    unsafe impl NSObjectProtocol for OverlayView {}

    impl OverlayView {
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

            // 1. Window background (zero-flicker single pass)
            let bg_alpha = if st.prefs.floating {
                f64::from(st.prefs.floating_opacity) / 100.0
            } else {
                1.0
            };
            if bg_alpha > 0.001 {
                ns_color_hex(&st.prefs.bg_color, bg_alpha).setFill();
                NSBezierPath::fillRect(bounds);
            } else {
                NSColor::clearColor().setFill();
                NSBezierPath::fillRect(bounds);
            }

            // 2. Subtitle boxes (or edit boxes)
            let ui_lang = UiLang::resolve(&st.prefs.ui_lang);
            let show_boxes = !st.prefs.hide_subtitles || st.editing;
            if show_boxes {
                let src_rect = pct_to_rect(bounds, st.prefs.boxes.src);
                let dst_rect = pct_to_rect(bounds, st.prefs.boxes.dst);
                let cap_alpha = f64::from(st.prefs.caption_opacity) / 100.0;

                // Source caption box
                if st.editing || !st.src_text.trim().is_empty() {
                    let text = if st.src_text.trim().is_empty() && st.editing {
                        tr(
                            ui_lang,
                            "음성인식 자막 영역 (드래그하여 이동 · 모서리로 크기 조절)",
                            "音声認識字幕エリア（ドラッグで移動・角でサイズ変更）",
                            "Speech Caption Area (Drag to move · Handles to resize)",
                        )
                    } else {
                        st.src_text.as_str()
                    };
                    draw_caption_box(
                        src_rect,
                        text,
                        &st.prefs.src_font,
                        f64::from(st.prefs.src_size),
                        &st.prefs.src_color,
                        cap_alpha,
                        st.editing,
                        tr(ui_lang, "음성인식 자막", "音声認識字幕", "Speech"),
                        ns_color_hex("#3b82f6", 0.95),
                    );
                }

                // Translated caption box
                if st.prefs.translate_enabled && (st.editing || !st.dst_text.trim().is_empty()) {
                    let text = if st.dst_text.trim().is_empty() && st.editing {
                        tr(
                            ui_lang,
                            "번역 자막 영역 (드래그하여 이동 · 모서리로 크기 조절)",
                            "翻訳字幕エリア（ドラッグで移動・角でサイズ変更）",
                            "Translation Caption Area (Drag to move · Handles to resize)",
                        )
                    } else {
                        st.dst_text.as_str()
                    };
                    draw_caption_box(
                        dst_rect,
                        text,
                        &st.prefs.dst_font,
                        f64::from(st.prefs.dst_size),
                        &st.prefs.dst_color,
                        cap_alpha,
                        st.editing,
                        tr(ui_lang, "번역 자막", "翻訳字幕", "Translation"),
                        ns_color_hex("#eab308", 0.95),
                    );
                }

                // Optional subtle corner-bracket borders around speech/translation caption boxes (off by default)
                if st.running
                    && !st.editing
                    && st.prefs.caption_border_enabled
                    && st.prefs.caption_border_opacity > 0
                {
                    let b_alpha = (f64::from(st.prefs.caption_border_opacity) / 100.0).clamp(0.0, 1.0);
                    let b_hex = if st.prefs.caption_border_color.trim().is_empty() {
                        "#38bdf8"
                    } else {
                        st.prefs.caption_border_color.as_str()
                    };
                    draw_corner_brackets(src_rect, ns_color_hex(b_hex, b_alpha));
                    if st.prefs.translate_enabled {
                        draw_corner_brackets(dst_rect, ns_color_hex(b_hex, b_alpha));
                    }
                }
            }

            // 3. Edit toolbar banner at top-center
            st.edit_buttons.clear();
            if st.editing {
                let buttons = draw_edit_toolbar(bounds, ui_lang);
                st.edit_buttons = buttons;
            }

            // 4. Toast notification pill
            if let Some(ref msg) = st.toast {
                draw_toast(bounds, msg, st.editing);
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let pt = self.convertPoint_fromView(event.locationInWindow(), None);
            let bounds = self.bounds();

            let mut clicked_action: Option<AppAction> = None;
            {
                let mut st = self.ivars().inner.borrow_mut();
                if !st.editing {
                    return;
                }
                for btn in &st.edit_buttons {
                    if rect_contains(btn.rect, pt) {
                        clicked_action = Some(btn.action.clone());
                        break;
                    }
                }
                if clicked_action.is_none() {
                    let boxes = st.prefs.boxes;
                    let src_rect = pct_to_rect(bounds, boxes.src);
                    let dst_rect = pct_to_rect(bounds, boxes.dst);
                    let target = hit_test_box(dst_rect, BoxKind::Dst, pt)
                        .or_else(|| hit_test_box(src_rect, BoxKind::Src, pt));
                    if let Some(t) = target {
                        let start_box = match t {
                            DragTarget::Move(BoxKind::Src) | DragTarget::Resize(BoxKind::Src, _) => {
                                boxes.src
                            }
                            DragTarget::Move(BoxKind::Dst) | DragTarget::Resize(BoxKind::Dst, _) => {
                                boxes.dst
                            }
                        };
                        st.drag = Some((t, pt, start_box));
                    } else {
                        // Clicking outside both subtitle boxes & toolbar finishes editing
                        clicked_action = Some(AppAction::ExitEditLayout);
                    }
                }
            }

            if let Some(action) = clicked_action {
                let cb = self.ivars().inner.borrow().on_action.clone();
                if let Some(cb) = cb {
                    cb(action);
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

            let updated_boxes: Option<CaptionBoxes> = {
                let mut st = self.ivars().inner.borrow_mut();
                let Some((target, start_pt, start_box)) = st.drag else {
                    return;
                };
                let dx_pct = (pt.x - start_pt.x) / bounds.size.width * 100.0;
                let dy_pct = (pt.y - start_pt.y) / bounds.size.height * 100.0;

                let next = apply_drag(start_box, target, dx_pct, dy_pct).clamp();
                match target {
                    DragTarget::Move(BoxKind::Src) | DragTarget::Resize(BoxKind::Src, _) => {
                        st.prefs.boxes.src = next;
                    }
                    DragTarget::Move(BoxKind::Dst) | DragTarget::Resize(BoxKind::Dst, _) => {
                        st.prefs.boxes.dst = next;
                    }
                }
                Some(st.prefs.boxes)
            };

            self.setNeedsDisplay(true);
            if let Some(boxes) = updated_boxes {
                let cb = self.ivars().inner.borrow().on_boxes_changed.clone();
                if let Some(cb) = cb {
                    cb(boxes);
                }
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.ivars().inner.borrow_mut().drag = None;
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            // Esc (keyCode 53) exits edit mode
            if event.keyCode() == 53 {
                let cb = {
                    let st = self.ivars().inner.borrow();
                    if st.editing {
                        st.on_action.clone()
                    } else {
                        None
                    }
                };
                if let Some(cb) = cb {
                    cb(AppAction::ExitEditLayout);
                }
            }
        }
    }
);

impl OverlayView {
    pub fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(OverlayViewIvars {
            inner: RefCell::new(OverlayViewState::default()),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    pub fn update(
        &self,
        prefs: &Prefs,
        src_text: &str,
        dst_text: &str,
        running: bool,
        editing: bool,
        toast: Option<&str>,
    ) {
        {
            let mut st = self.ivars().inner.borrow_mut();
            st.prefs = prefs.clone();
            st.src_text.clear();
            st.src_text.push_str(src_text);
            st.dst_text.clear();
            st.dst_text.push_str(dst_text);
            st.running = running;
        st.editing = editing;
            st.toast = toast.map(str::to_owned);
        }
        self.setNeedsDisplay(true);
    }

    pub fn box_inner_width(&self, is_src: bool) -> f64 {
        let bounds = self.bounds();
        let st = self.ivars().inner.borrow();
        let pct = if is_src {
            st.prefs.boxes.src.width
        } else {
            st.prefs.boxes.dst.width
        };
        (bounds.size.width * pct / 100.0 - 36.0).max(80.0)
    }
}

pub struct OverlayWindow {
    pub window: Retained<NSWindow>,
    pub view: Retained<OverlayView>,
    src_edit_badge: HoverEditBadge,
    dst_edit_badge: HoverEditBadge,
    saved_normal_frame: RefCell<Option<CGRect>>,
}

impl OverlayWindow {
    pub fn new(mtm: MainThreadMarker, screen_frame: CGRect, prefs: &Prefs) -> Self {
        let mask = if prefs.floating {
            NSWindowStyleMask::Borderless
        } else {
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable
        };

        let init_frame = if prefs.floating {
            screen_frame
        } else {
            centered_normal_frame(screen_frame)
        };

        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                init_frame,
                mask,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setTitle(&objc2_foundation::NSString::from_str("Scripter"));
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        unsafe { window.setReleasedWhenClosed(false) };
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );

        let content_bounds = CGRect::new(CGPoint::new(0.0, 0.0), init_frame.size);
        let view = OverlayView::new(mtm, content_bounds);
        window.setContentView(Some(&view));

        let src_edit_badge = HoverEditBadge::new(mtm, "#38bdf8", AppAction::ToggleEditLayout);
        let dst_edit_badge = HoverEditBadge::new(mtm, "#facc15", AppAction::ToggleEditLayout);

        let this = Self {
            window,
            view,
            src_edit_badge,
            dst_edit_badge,
            saved_normal_frame: RefCell::new(None),
        };
        this.apply_window_mode(prefs, false, screen_frame);
        this.window.orderFrontRegardless();
        this
    }

    pub fn set_callbacks(
        &self,
        on_action: impl Fn(AppAction) + 'static,
        on_boxes_changed: impl Fn(CaptionBoxes) + 'static,
    ) {
        let action_rc: Rc<dyn Fn(AppAction)> = Rc::new(on_action);
        {
            let mut st = self.view.ivars().inner.borrow_mut();
            st.on_action = Some(Rc::clone(&action_rc));
            st.on_boxes_changed = Some(Rc::new(on_boxes_changed));
        }
        self.src_edit_badge.set_on_action(Rc::clone(&action_rc));
        self.dst_edit_badge.set_on_action(action_rc);
    }

    /// Shows the top-right `✎` edit icon ONLY while hovering the upper-right corner of
    /// either the speech caption box (`boxes.src`) or the translation caption box (`boxes.dst`).
    pub fn update_hover(&self, prefs: &Prefs, suppressed: bool, screen_frame: CGRect) {
        if suppressed || prefs.hide_subtitles {
            self.src_edit_badge.hide();
            self.dst_edit_badge.hide();
            return;
        }
        let target_frame = if prefs.floating {
            screen_frame
        } else {
            self.window.frame()
        };
        self.src_edit_badge
            .update_corner_hover(true, prefs.boxes.src, target_frame);
        self.dst_edit_badge.update_corner_hover(
            prefs.translate_enabled,
            prefs.boxes.dst,
            target_frame,
        );
    }

    pub fn apply_window_mode(&self, prefs: &Prefs, editing: bool, screen_frame: CGRect) {
        if prefs.floating {
            // Save non-floating frame if transitioning from normal window
            if self.window.styleMask().contains(NSWindowStyleMask::Titled) {
                *self.saved_normal_frame.borrow_mut() = Some(self.window.frame());
            }
            self.window.setStyleMask(NSWindowStyleMask::Borderless);
            self.window.setHasShadow(false);
            self.window.setLevel(FLOATING_WINDOW_LEVEL);
            self.window.setMovableByWindowBackground(false);
            self.window.setFrame_display(screen_frame, true);
            self.window
                .setIgnoresMouseEvents(prefs.click_through && !editing);
        } else {
            self.window.setIgnoresMouseEvents(false);
            self.window.setStyleMask(
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable,
            );
            self.window.setTitle(&objc2_foundation::NSString::from_str("Scripter"));
            self.window.setHasShadow(true);
            self.window.setLevel(if prefs.always_on_top {
                FLOATING_WINDOW_LEVEL
            } else {
                NORMAL_WINDOW_LEVEL
            });
            self.window.setMovableByWindowBackground(!editing);
            let target = self
                .saved_normal_frame
                .borrow()
                .unwrap_or_else(|| centered_normal_frame(screen_frame));
            self.window.setFrame_display(target, true);
        }
        self.window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        if editing {
            self.window.makeKeyAndOrderFront(None);
            let _ = self.window.makeFirstResponder(Some(&self.view));
        } else {
            self.window.orderFrontRegardless();
        }
    }

    pub fn update_passthrough(&self, prefs: &Prefs, editing: bool) {
        if prefs.floating {
            self.window
                .setIgnoresMouseEvents(prefs.click_through && !editing);
        } else {
            self.window.setIgnoresMouseEvents(false);
            self.window.setMovableByWindowBackground(!editing);
        }
    }
}

fn centered_normal_frame(screen: CGRect) -> CGRect {
    let w = NORMAL_WINDOW_W.min(screen.size.width * 0.92);
    let h = NORMAL_WINDOW_H.min(screen.size.height * 0.88);
    let x = screen.origin.x + (screen.size.width - w) / 2.0;
    let y = screen.origin.y + (screen.size.height - h) / 2.0;
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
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

#[allow(clippy::too_many_arguments)]
fn draw_caption_box(
    rect: CGRect,
    text: &str,
    font_id: &str,
    font_size: f64,
    color_hex: &str,
    caption_alpha: f64,
    editing: bool,
    tag: &str,
    accent: objc2::rc::Retained<NSColor>,
) {
    let radius = 12.0;
    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, radius, radius);

    // Caption backdrop pill
    let effective_alpha = if editing {
        caption_alpha.max(0.32)
    } else {
        caption_alpha
    };
    if effective_alpha > 0.001 {
        NSColor::colorWithSRGBRed_green_blue_alpha(0.04, 0.05, 0.08, effective_alpha).setFill();
        path.fill();
    }

    // Subtitle text with subtle dark shadow for crisp readability even at 0% backdrop
    let font = ns_font(font_id, font_size);
    let inset = CGRect::new(
        CGPoint::new(rect.origin.x + 18.0, rect.origin.y + 8.0),
        CGSize::new((rect.size.width - 36.0).max(20.0), (rect.size.height - 16.0).max(20.0)),
    );

    let shadow_attr = make_attributed_string(
        text,
        &font,
        &NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.85),
        NSTextAlignment::Center,
    );
    let text_attr = make_attributed_string(
        text,
        &font,
        &ns_color_hex(color_hex, 1.0),
        NSTextAlignment::Center,
    );

    let measured = text_attr.boundingRectWithSize_options_context(
        CGSize::new(inset.size.width, inset.size.height),
        objc2_app_kit::NSStringDrawingOptions::UsesLineFragmentOrigin
            | objc2_app_kit::NSStringDrawingOptions::UsesFontLeading,
        None,
    );
    let text_y = inset.origin.y + ((inset.size.height - measured.size.height) / 2.0).max(0.0);
    let draw_rect = CGRect::new(
        CGPoint::new(inset.origin.x, text_y),
        CGSize::new(inset.size.width, inset.size.height),
    );
    let shadow_rect = CGRect::new(
        CGPoint::new(draw_rect.origin.x + 1.5, draw_rect.origin.y + 1.5),
        draw_rect.size,
    );
    shadow_attr.drawInRect(shadow_rect);
    text_attr.drawInRect(draw_rect);

    if editing {
        // Dashed border + badge + 8 resize handles
        accent.setStroke();
        path.setLineWidth(2.0);
        let dash: [CGFloat; 2] = [6.0, 4.0];
        unsafe {
            path.setLineDash_count_phase(dash.as_ptr(), 2, 0.0);
        }
        path.stroke();

        // Tag pill at top-left
        let tag_rect = CGRect::new(
            CGPoint::new(rect.origin.x + 8.0, (rect.origin.y - 24.0).max(4.0)),
            CGSize::new(104.0, 20.0),
        );
        let tag_bg = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(tag_rect, 6.0, 6.0);
        accent.setFill();
        tag_bg.fill();
        let tag_str = make_attributed_string(
            tag,
            &ns_font_bold(11.0),
            &NSColor::whiteColor(),
            NSTextAlignment::Center,
        );
        tag_str.drawInRect(CGRect::new(
            CGPoint::new(tag_rect.origin.x, tag_rect.origin.y + 3.0),
            tag_rect.size,
        ));

        for (_, hrect) in handle_rects(rect) {
            let hp = NSBezierPath::bezierPathWithOvalInRect(hrect);
            NSColor::whiteColor().setFill();
            hp.fill();
            accent.setStroke();
            hp.setLineWidth(2.0);
            hp.stroke();
        }
    }
}

fn draw_edit_toolbar(bounds: CGRect, lang: UiLang) -> Vec<EditButtonRect> {
    let specs: [(&str, bool, AppAction); 7] = [
        (
            position_preset_label(lang, "bottom"),
            false,
            AppAction::ApplyPositionPreset("bottom".to_owned()),
        ),
        (
            position_preset_label(lang, "top"),
            false,
            AppAction::ApplyPositionPreset("top".to_owned()),
        ),
        (
            position_preset_label(lang, "center"),
            false,
            AppAction::ApplyPositionPreset("center".to_owned()),
        ),
        (
            position_preset_label(lang, "left"),
            false,
            AppAction::ApplyPositionPreset("left".to_owned()),
        ),
        (
            position_preset_label(lang, "right"),
            false,
            AppAction::ApplyPositionPreset("right".to_owned()),
        ),
        (
            tr(lang, "기본 위치 초기화", "初期位置にリセット", "Reset Default"),
            false,
            AppAction::ResetLayout,
        ),
        (
            tr(lang, "편집 완료 (Esc)", "編集完了 (Esc)", "Done (Esc)"),
            true,
            AppAction::ExitEditLayout,
        ),
    ];

    let widths: [f64; 7] = [66.0, 56.0, 66.0, 58.0, 66.0, 134.0, 124.0];
    let gap = 8.0;
    let total_w: f64 = widths.iter().sum::<f64>() + gap * (widths.len() as f64 - 1.0) + 24.0;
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

    let mut out = Vec::with_capacity(specs.len());
    let mut cx = bar_x + 12.0;
    let font = NSFont::systemFontOfSize_weight(12.5, unsafe {
        objc2_app_kit::NSFontWeightSemibold
    });

    for ((label, accent, action), w) in specs.into_iter().zip(widths) {
        let r = CGRect::new(CGPoint::new(cx, bar_y + 7.0), CGSize::new(w, 30.0));
        let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(r, 7.0, 7.0);
        if accent {
            ns_color_hex("#2563eb", 1.0).setFill();
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.12).setFill();
        }
        p.fill();

        let attr = make_attributed_string(label, &font, &NSColor::whiteColor(), NSTextAlignment::Center);
        attr.drawInRect(CGRect::new(
            CGPoint::new(r.origin.x, r.origin.y + 6.5),
            r.size,
        ));
        out.push(EditButtonRect {
            rect: r,
            label,
            accent,
            action,
        });
        cx += w + gap;
    }
    let _ = out.iter().map(|b| (b.label, b.accent)).count();
    out
}

fn draw_toast(bounds: CGRect, msg: &str, editing: bool) {
    let font = ns_font("system", 13.5);
    let attr = make_attributed_string(msg, &font, &NSColor::whiteColor(), NSTextAlignment::Center);
    let sz = attr.size();
    let w = (sz.width + 32.0).clamp(120.0, 540.0);
    let h = 34.0;
    let x = (bounds.size.width - w) / 2.0;
    let y = if editing { 98.0 } else { 48.0 };
    let rect = CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));
    let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, 17.0, 17.0);
    NSColor::colorWithSRGBRed_green_blue_alpha(0.07, 0.09, 0.14, 0.90).setFill();
    p.fill();
    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.18).setStroke();
    p.setLineWidth(1.0);
    p.stroke();
    attr.drawInRect(CGRect::new(
        CGPoint::new(rect.origin.x + 8.0, rect.origin.y + 8.0),
        CGSize::new(rect.size.width - 16.0, rect.size.height - 8.0),
    ));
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

fn hit_test_box(rect: CGRect, kind: BoxKind, pt: CGPoint) -> Option<DragTarget> {
    for (dir, hr) in handle_rects(rect) {
        let expanded = CGRect::new(
            CGPoint::new(hr.origin.x - 4.0, hr.origin.y - 4.0),
            CGSize::new(hr.size.width + 8.0, hr.size.height + 8.0),
        );
        if rect_contains(expanded, pt) {
            return Some(DragTarget::Resize(kind, dir));
        }
    }
    if rect_contains(rect, pt) {
        return Some(DragTarget::Move(kind));
    }
    None
}

fn rect_contains(r: CGRect, pt: CGPoint) -> bool {
    pt.x >= r.origin.x
        && pt.x <= r.origin.x + r.size.width
        && pt.y >= r.origin.y
        && pt.y <= r.origin.y + r.size.height
}

fn apply_drag(start: BoxRectPct, target: DragTarget, dx: f64, dy: f64) -> BoxRectPct {
    let mut b = start;
    match target {
        DragTarget::Move(_) => {
            b.left += dx;
            b.top += dy;
        }
        DragTarget::Resize(_, dir) => {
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
