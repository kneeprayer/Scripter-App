//! Native macOS system permission preflight checks & startup guide window.
//!
//! Checks permissions silently (without triggering OS popup storms):
//! - Screen & System Audio Recording (`CGPreflightScreenCaptureAccess`)
//! - Microphone (`AVCaptureDevice.authorizationStatusForMediaType("soun")`)
//! - Accessibility (`AXIsProcessTrusted`, optional for global shortcuts)

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyClass;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSBackingStoreType,
    NSBezelStyle, NSButton, NSButtonType, NSColor, NSControl, NSFont, NSFontWeightBold,
    NSFontWeightMedium, NSFontWeightSemibold, NSTextField, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};

use crate::i18n::{UiLang, tr};
use crate::macos_helpers::{ns_color_hex, selected_screen_frame};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicAuthStatus {
    Authorized,
    NotDetermined,
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionSnapshot {
    pub screen_capture: bool,
    pub microphone: MicAuthStatus,
    /// True once system audio really came through; false means unknown, not denied.
    pub system_audio_heard: bool,
    pub accessibility: bool,
}

impl PermissionSnapshot {
    /// Returns true if any essential permission (Screen Recording or Microphone) is not granted.
    pub fn missing_essential(&self) -> bool {
        !self.screen_capture || self.microphone != MicAuthStatus::Authorized
    }
}

/// Silent preflight check for macOS Screen & System Audio Recording permission.
/// Never opens an OS popup dialog.
pub fn has_screen_capture_access() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// Requests Screen Capture access once (registers Scripter in System Settings list).
pub fn request_screen_capture_access_once() -> bool {
    unsafe { CGRequestScreenCaptureAccess() }
}

/// Silent preflight check for macOS Microphone permission (`AVCaptureDevice`).
/// Never opens an OS popup dialog.
pub fn microphone_auth_status() -> MicAuthStatus {
    let Some(cls) = AnyClass::get(c"AVCaptureDevice") else {
        return MicAuthStatus::Authorized;
    };
    let media_type = NSString::from_str("soun"); // AVMediaTypeAudio
    let status: isize = unsafe { msg_send![cls, authorizationStatusForMediaType: &*media_type] };
    match status {
        3 => MicAuthStatus::Authorized,
        0 => MicAuthStatus::NotDetermined,
        _ => MicAuthStatus::Denied,
    }
}

/// Requests Microphone access once when status is NotDetermined (never called on startup).
pub fn request_microphone_access_once() {
    if microphone_auth_status() != MicAuthStatus::NotDetermined {
        return;
    }
    if let Some(cls) = AnyClass::get(c"AVCaptureDevice") {
        let media_type = NSString::from_str("soun");
        let block = block2::RcBlock::new(|_granted: objc2::runtime::Bool| {});
        unsafe {
            let _: () = msg_send![
                cls,
                requestAccessForMediaType: &*media_type,
                completionHandler: &*block
            ];
        }
    }
}

/// Silent preflight check for macOS Accessibility permission (for global shortcuts).
pub fn has_accessibility_access() -> bool {
    unsafe { AXIsProcessTrusted() }
}

pub fn check_permissions() -> PermissionSnapshot {
    PermissionSnapshot {
        screen_capture: has_screen_capture_access(),
        microphone: microphone_auth_status(),
        system_audio_heard: crate::loopback::system_audio_heard(),
        accessibility: has_accessibility_access(),
    }
}

pub fn open_privacy_pane(pane: &str) {
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
    let _ = Command::new("open").arg(url).spawn();
}

/// Resolves the `.app` bundle path containing the running executable, if launched from an app bundle.
pub fn current_app_bundle_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // .../Scripter.app/Contents/MacOS/scripter-desktop -> .../Scripter.app
    let app = exe.parent()?.parent()?.parent()?;
    if app.extension().and_then(|e| e.to_str()) == Some("app") {
        Some(app.to_path_buf())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Native macOS Permissions Guide Window
// ---------------------------------------------------------------------------

const WIN_W: f64 = 600.0;
const CONTENT_H: f64 = 564.0;

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    pub struct PermFlippedView;

    unsafe impl NSObjectProtocol for PermFlippedView {}

    impl PermFlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl PermFlippedView {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

type PermCallback = Rc<dyn Fn()>;

pub struct PermHubIvars {
    callbacks: RefCell<Vec<PermCallback>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PermHubIvars]
    pub struct PermActionHub;

    unsafe impl NSObjectProtocol for PermActionHub {}

    impl PermActionHub {
        #[unsafe(method(onClick:))]
        fn on_click(&self, sender: &NSObject) {
            let tag: isize = unsafe { msg_send![sender, tag] };
            let cb = if tag >= 0 {
                self.ivars().callbacks.borrow().get(tag as usize).cloned()
            } else {
                None
            };
            if let Some(cb) = cb {
                cb();
            }
        }
    }
);

impl PermActionHub {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PermHubIvars {
            callbacks: RefCell::new(Vec::new()),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn clear(&self) {
        self.ivars().callbacks.borrow_mut().clear();
    }

    fn bind<F: Fn() + 'static>(&self, ctrl: &NSControl, f: F) {
        let idx = {
            let mut cbs = self.ivars().callbacks.borrow_mut();
            let idx = cbs.len() as isize;
            cbs.push(Rc::new(f));
            idx
        };
        ctrl.setTag(idx);
        unsafe {
            ctrl.setTarget(Some(self));
            ctrl.setAction(Some(sel!(onClick:)));
        }
    }
}

pub struct PermissionsWindow {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    content: Retained<PermFlippedView>,
    hub: Retained<PermActionHub>,
}

impl PermissionsWindow {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let screen = selected_screen_frame(mtm, 0);
        let content_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(WIN_W, CONTENT_H));
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                content_rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        let outer = window.frameRectForContentRect(content_rect);
        let centered = CGRect::new(
            CGPoint::new(
                screen.origin.x + (screen.size.width - outer.size.width) / 2.0,
                screen.origin.y + (screen.size.height - outer.size.height) / 2.0,
            ),
            outer.size,
        );
        window.setFrame_display(centered, false);
        window.setTitle(&NSString::from_str("Scripter 시스템 권한 설정 안내"));
        unsafe { window.setReleasedWhenClosed(false) };
        window.setLevel(5);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );

        let content = PermFlippedView::new(mtm, content_rect);
        window.setContentView(Some(&content));

        Self {
            mtm,
            window,
            content,
            hub: PermActionHub::new(mtm),
        }
    }

    pub fn open(&self, lang: UiLang, monitor_idx: usize) {
        let screen = selected_screen_frame(self.mtm, monitor_idx);
        let content_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(WIN_W, CONTENT_H));
        let outer = self.window.frameRectForContentRect(content_rect);
        let rect = CGRect::new(
            CGPoint::new(
                screen.origin.x + (screen.size.width - outer.size.width) / 2.0,
                screen.origin.y + (screen.size.height - outer.size.height) / 2.0,
            ),
            outer.size,
        );
        self.window.setFrame_display(rect, true);
        self.content.setFrame(content_rect);
        self.rebuild(lang);
        self.window.makeKeyAndOrderFront(None);
        let app = NSApplication::sharedApplication(self.mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }

    pub fn close(&self) {
        self.window.orderOut(None);
    }

    pub fn is_visible(&self) -> bool {
        self.window.isVisible()
    }

    pub fn rebuild(&self, l: UiLang) {
        let subs = self.content.subviews();
        for i in (0..subs.count()).rev() {
            subs.objectAtIndex(i).removeFromSuperview();
        }
        self.hub.clear();

        let snap = check_permissions();
        self.window.setTitle(&NSString::from_str(tr(
            l,
            "Scripter 시스템 권한 설정 안내",
            "Scripter システム権限ガイド",
            "Scripter System Permissions Setup",
        )));

        // Header
        let heading = make_label(
            self.mtm,
            tr(
                l,
                "macOS 시스템 권한 설정이 필요합니다",
                "macOS システム権限の設定が必要です",
                "macOS System Permissions Required",
            ),
            17.5,
            true,
            false,
        );
        heading.setFrame(CGRect::new(CGPoint::new(24.0, 20.0), CGSize::new(552.0, 24.0)));
        self.content.addSubview(&heading);

        let desc = make_label(
            self.mtm,
            tr(
                l,
                "실시간 화면 OCR·시스템 오디오 루프백·음성인식을 위해 아래 권한을 허용해 주세요.\n권한이 허용되면 자동으로 감지해 안내창이 닫히고 재시작 여부를 확인합니다.",
                "リアルタイム画面OCR・ループバック・音声認識のため、以下の権限を許可してください。\n権限が許可されると自動検知してこの画面を閉じ、再起動を確認します。",
                "Grant the permissions below for live Screen OCR, loopback audio, and speech capture.\nChanges are detected automatically — this window will close and offer to restart.",
            ),
            12.0,
            false,
            true,
        );
        desc.setFrame(CGRect::new(CGPoint::new(24.0, 50.0), CGSize::new(552.0, 38.0)));
        self.content.addSubview(&desc);

        // 1. Screen Recording (OCR)
        self.add_perm_row(
            98.0,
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
            l,
            move || {
                let _ = request_screen_capture_access_once();
                open_privacy_pane("Privacy_ScreenCapture");
            },
        );

        // 2. System Audio Recording (PC playback loopback speech recognition)
        self.add_perm_row(
            182.0,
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
            l,
            move || {
                std::thread::spawn(|| {
                    let _ = crate::loopback::probe_system_audio_capture();
                });
                open_privacy_pane("Privacy_ScreenCapture");
            },
        );

        // 3. Microphone
        let mic_ok = snap.microphone == MicAuthStatus::Authorized;
        self.add_perm_row(
            266.0,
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
            l,
            move || {
                if microphone_auth_status() == MicAuthStatus::NotDetermined {
                    request_microphone_access_once();
                } else {
                    open_privacy_pane("Privacy_Microphone");
                }
            },
        );

        // 4. Accessibility (recommended for global hotkeys)
        self.add_perm_row(
            350.0,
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
            l,
            move || {
                open_privacy_pane("Privacy_Accessibility");
            },
        );

        // Helpful tip when macOS keeps a stale ad-hoc signature toggle enabled after rebuild
        let tip_card = PermFlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(24.0, 434.0), CGSize::new(552.0, 44.0)),
        );
        tip_card.setWantsLayer(true);
        unsafe {
            if let Some(layer) = tip_card.layer() {
                let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.58, 0.12, 0.14).CGColor();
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
        tip_lbl.setFrame(CGRect::new(CGPoint::new(12.0, 7.0), CGSize::new(528.0, 32.0)));
        wrap_lines(&tip_lbl);
        tip_card.addSubview(&tip_lbl);
        self.content.addSubview(&tip_card);

        // Bottom live auto-check status + Close button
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
        status_lbl.setFrame(CGRect::new(CGPoint::new(24.0, 512.0), CGSize::new(430.0, 22.0)));
        if !snap.missing_essential() {
            status_lbl.setTextColor(Some(&ns_color_hex("#16a34a", 1.0)));
        }
        self.content.addSubview(&status_lbl);

        let close_btn = make_push_button(
            self.mtm,
            tr(l, "닫기", "閉じる", "Close"),
        );
        close_btn.setFrame(CGRect::new(CGPoint::new(476.0, 508.0), CGSize::new(100.0, 30.0)));
        let win_clone = self.window.clone();
        self.hub.bind(&close_btn, move || {
            win_clone.orderOut(None);
        });
        self.content.addSubview(&close_btn);
    }

    #[allow(clippy::too_many_arguments)]
    fn add_perm_row(
        &self,
        y: f64,
        title: &str,
        subtitle: &str,
        granted: Option<bool>,
        required: bool,
        l: UiLang,
        on_open_settings: impl Fn() + 'static,
    ) {
        let card = PermFlippedView::new(
            self.mtm,
            CGRect::new(CGPoint::new(24.0, y), CGSize::new(552.0, 74.0)),
        );
        card.setWantsLayer(true);
        unsafe {
            if let Some(layer) = card.layer() {
                let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.5, 0.5, 0.55, 0.10).CGColor();
                let _: () = msg_send![&*layer, setBackgroundColor: &*bg];
                let _: () = msg_send![&*layer, setCornerRadius: 10.0_f64];
            }
        }

        let t_lbl = make_label(self.mtm, title, 13.0, true, false);
        t_lbl.setFrame(CGRect::new(CGPoint::new(14.0, 10.0), CGSize::new(392.0, 18.0)));
        card.addSubview(&t_lbl);

        let sub_lbl = make_label(self.mtm, subtitle, 11.2, false, true);
        sub_lbl.setFrame(CGRect::new(CGPoint::new(14.0, 31.0), CGSize::new(392.0, 34.0)));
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
        badge.setFrame(CGRect::new(CGPoint::new(418.0, 10.0), CGSize::new(120.0, 18.0)));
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
        btn.setFrame(CGRect::new(CGPoint::new(414.0, 35.0), CGSize::new(126.0, 28.0)));
        if known && !granted && required {
            btn.setContentTintColor(Some(&NSColor::controlAccentColor()));
        }
        self.hub.bind(&btn, on_open_settings);
        card.addSubview(&btn);

        self.content.addSubview(&card);
    }
}

/// Displays a native macOS confirmation dialog asking whether to restart Scripter now.
/// Returns `true` if the user clicked "지금 재시작".
pub fn confirm_restart_after_permissions(mtm: MainThreadMarker, l: UiLang) -> bool {
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    alert.setMessageText(&NSString::from_str(tr(
        l,
        "권한 설정이 완료되었습니다",
        "権限の設定が完了しました",
        "Permissions Setup Complete",
    )));
    alert.setInformativeText(&NSString::from_str(tr(
        l,
        "변경된 macOS 시스템 권한을 즉시 적용하기 위해 Scripter를 지금 재시작하시겠습니까?",
        "変更された macOS システム権限を確実に反映するため、Scripter を今すぐ再起動しますか？",
        "Would you like to restart Scripter now so the updated macOS permissions take effect?",
    )));
    alert.addButtonWithTitle(&NSString::from_str(tr(
        l,
        "지금 재시작",
        "今すぐ再起動",
        "Restart Now",
    )));
    alert.addButtonWithTitle(&NSString::from_str(tr(
        l,
        "나중에",
        "後で",
        "Later",
    )));

    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);

    let resp = alert.runModal();
    resp == NSAlertFirstButtonReturn
}

/// Lets a label use its full frame height instead of clipping after the first line.
pub fn wrap_lines(label: &NSTextField) {
    label.setUsesSingleLineMode(false);
    unsafe {
        let cell: Retained<NSObject> = msg_send![label, cell];
        let _: () = msg_send![&*cell, setWraps: true];
    }
}

/// Bottom line once Screen Recording and Microphone are granted. System audio consent cannot be
/// queried, so it is only included after sound really came through.
pub fn granted_status_text(l: UiLang, system_audio_heard: bool) -> &'static str {
    if system_audio_heard {
        tr(
            l,
            "✓ 필수 권한이 모두 허용되었습니다.",
            "✓ 必須権限はすべて許可されています。",
            "✓ All essential permissions are granted.",
        )
    } else {
        tr(
            l,
            "✓ 화면 녹음 · 마이크 허용됨 (시스템 오디오는 미확인)",
            "✓ 画面収録・マイク許可済み（システム音声は未確認）",
            "✓ Screen & mic granted (system audio not verified yet)",
        )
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
    let font = if bold && size >= 16.0 {
        NSFont::systemFontOfSize_weight(size, unsafe { NSFontWeightBold })
    } else if bold {
        NSFont::systemFontOfSize_weight(size, unsafe { NSFontWeightSemibold })
    } else {
        NSFont::systemFontOfSize_weight(size, unsafe { NSFontWeightMedium })
    };
    tf.setFont(Some(&font));
    if secondary {
        tf.setTextColor(Some(&NSColor::secondaryLabelColor()));
    } else {
        tf.setTextColor(Some(&NSColor::labelColor()));
    }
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
