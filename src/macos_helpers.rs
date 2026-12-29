//! Native macOS AppKit helpers (colors, fonts, images, monitors, text line measurement, folder picker).

use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker, msg_send};
use objc2_app_kit::{
    NSApplication, NSColor, NSColorSpace, NSFont, NSFontWeightHeavy, NSFontWeightSemibold,
    NSImage, NSLayoutManager, NSModalResponseOK, NSOpenPanel, NSMutableParagraphStyle,
    NSPasteboard, NSPasteboardTypeString, NSScreen, NSTextAlignment, NSTextContainer,
    NSTextStorage, NSAppearanceNameDarkAqua, NSFontAttributeName, NSForegroundColorAttributeName,
    NSParagraphStyleAttributeName,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSAttributedString, NSData, NSDictionary, NSString};

use crate::app_state::MonitorInfo;
use crate::i18n::{UiLang, tr};
use crate::prefs::{format_hex_rgb, parse_hex_rgb};

pub fn ns_color_hex(hex: &str, alpha: f64) -> Retained<NSColor> {
    let (r, g, b) = parse_hex_rgb(hex);
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, alpha)
}

pub fn hex_from_ns_color(color: &NSColor) -> String {
    let space = NSColorSpace::sRGBColorSpace();
    if let Some(rgb) = color.colorUsingColorSpace(&space) {
        let r = rgb.redComponent();
        let g = rgb.greenComponent();
        let b = rgb.blueComponent();
        return format_hex_rgb(r, g, b);
    }
    "#000000".to_owned()
}

pub fn ns_font(font_id: &str, size: f64) -> Retained<NSFont> {
    if font_id != "system" && !font_id.trim().is_empty() {
        let name = NSString::from_str(font_id);
        if let Some(f) = NSFont::fontWithName_size(&name, size) {
            return f;
        }
    }
    NSFont::systemFontOfSize_weight(size, unsafe { NSFontWeightSemibold })
}

pub fn ns_font_bold(size: f64) -> Retained<NSFont> {
    NSFont::systemFontOfSize_weight(size, unsafe { NSFontWeightHeavy })
}

pub fn ns_image_from_png_bytes(bytes: &[u8], pt_size: f64) -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(bytes);
    let img = NSImage::initWithData(NSImage::alloc(), &data)?;
    img.setSize(CGSize::new(pt_size, pt_size));
    Some(img)
}

pub fn is_macos_dark_mode(mtm: MainThreadMarker) -> bool {
    let app = NSApplication::sharedApplication(mtm);
    let appearance = app.effectiveAppearance();
    let name = appearance.name();
    let dark_name = unsafe { NSAppearanceNameDarkAqua };
    name.containsString(dark_name)
}

pub fn enumerate_monitors(mtm: MainThreadMarker, lang: UiLang) -> Vec<MonitorInfo> {
    let screens = NSScreen::screens(mtm);
    let mut out = Vec::new();
    let fallback = tr(lang, "모니터", "モニター", "Display");
    let primary_tag = tr(lang, "주 모니터", "メイン", "Primary");
    for i in 0..screens.count() {
        let s = screens.objectAtIndex(i);
        let f = s.frame();
        let name = s.localizedName().to_string();
        let display_name = if name.trim().is_empty() {
            fallback.to_owned()
        } else {
            name
        };
        let label = if i == 0 {
            format!(
                "{}. {display_name} ({primary_tag} · {}×{})",
                i + 1,
                f.size.width as i32,
                f.size.height as i32
            )
        } else {
            format!(
                "{}. {display_name} ({}×{})",
                i + 1,
                f.size.width as i32,
                f.size.height as i32
            )
        };
        let key = NSString::from_str("NSScreenNumber");
        let display_id: u32 = unsafe {
            let desc = s.deviceDescription();
            let val: Option<Retained<objc2::runtime::AnyObject>> =
                msg_send![&*desc, objectForKey: &*key];
            match val {
                Some(num) => msg_send![&*num, unsignedIntValue],
                None => 0,
            }
        };
        out.push(MonitorInfo {
            idx: i,
            display_id,
            label,
        });
    }
    out
}

pub fn selected_screen_frame(mtm: MainThreadMarker, idx: usize) -> CGRect {
    let screens = NSScreen::screens(mtm);
    let count = screens.count();
    if count == 0 {
        return CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1440.0, 900.0));
    }
    let s = screens.objectAtIndex(idx.min(count - 1));
    s.frame()
}

/// Counts how many wrapped visual lines `text` occupies inside `max_width` with `font`.
pub fn count_wrapped_lines(text: &str, font: &NSFont, max_width: f64) -> usize {
    if text.trim().is_empty() || max_width <= 8.0 {
        return 0;
    }
    unsafe {
        let paragraph = NSMutableParagraphStyle::new();
        paragraph.setAlignment(NSTextAlignment::Center);

        let keys: [&NSString; 2] = [NSFontAttributeName, NSParagraphStyleAttributeName];
        let vals: [&objc2::runtime::AnyObject; 2] = [
            &*(font as *const NSFont as *const objc2::runtime::AnyObject),
            &*(&*paragraph as *const NSMutableParagraphStyle as *const objc2::runtime::AnyObject),
        ];
        let attrs = NSDictionary::from_slices(&keys, &vals);
        let ns_str = NSString::from_str(text);
        let attr_str = NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &ns_str,
            Some(&attrs),
        );

        let storage = NSTextStorage::new();
        storage.setAttributedString(&attr_str);
        let manager = NSLayoutManager::new();
        let container = NSTextContainer::initWithSize(
            NSTextContainer::alloc(),
            CGSize::new(max_width, 10_000.0),
        );
        container.setLineFragmentPadding(0.0);
        manager.addTextContainer(&container);
        storage.addLayoutManager(&manager);

        let glyph_count = manager.numberOfGlyphs();
        if glyph_count == 0 {
            return 0;
        }
        let mut lines = 0usize;
        let mut idx = 0usize;
        while idx < glyph_count {
            let mut range = objc2_foundation::NSRange::new(0, 0);
            let _: CGRect = msg_send![
                &manager,
                lineFragmentRectForGlyphAtIndex: idx,
                effectiveRange: &mut range as *mut objc2_foundation::NSRange
            ];
            lines += 1;
            if range.length == 0 {
                break;
            }
            idx = range.location + range.length;
        }
        lines
    }
}

/// Truncates `text` to at most `max_lines` wrapped visual lines inside `max_width` with `font`,
/// appending `…` when clipped. Handles Korean, Japanese, English, and explicit newlines accurately.
pub fn truncate_to_max_lines(
    text: &str,
    font: &NSFont,
    max_width: f64,
    max_lines: usize,
) -> String {
    if text.trim().is_empty() || max_width <= 8.0 || max_lines == 0 {
        return text.to_owned();
    }
    unsafe {
        let paragraph = NSMutableParagraphStyle::new();
        paragraph.setAlignment(NSTextAlignment::Center);

        let keys: [&NSString; 2] = [NSFontAttributeName, NSParagraphStyleAttributeName];
        let vals: [&objc2::runtime::AnyObject; 2] = [
            &*(font as *const NSFont as *const objc2::runtime::AnyObject),
            &*(&*paragraph as *const NSMutableParagraphStyle as *const objc2::runtime::AnyObject),
        ];
        let attrs = NSDictionary::from_slices(&keys, &vals);
        let ns_str = NSString::from_str(text);
        let attr_str = NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &ns_str,
            Some(&attrs),
        );

        let storage = NSTextStorage::new();
        storage.setAttributedString(&attr_str);
        let manager = NSLayoutManager::new();
        let container = NSTextContainer::initWithSize(
            NSTextContainer::alloc(),
            CGSize::new(max_width, 10_000.0),
        );
        container.setLineFragmentPadding(0.0);
        manager.addTextContainer(&container);
        storage.addLayoutManager(&manager);

        let glyph_count = manager.numberOfGlyphs();
        if glyph_count == 0 {
            return text.to_owned();
        }
        let mut lines = 0usize;
        let mut idx = 0usize;
        let mut last_end_glyph = glyph_count;
        while idx < glyph_count {
            let mut range = objc2_foundation::NSRange::new(0, 0);
            let _: CGRect = msg_send![
                &manager,
                lineFragmentRectForGlyphAtIndex: idx,
                effectiveRange: &mut range as *mut objc2_foundation::NSRange
            ];
            lines += 1;
            if range.length == 0 {
                break;
            }
            idx = range.location + range.length;
            if lines == max_lines {
                last_end_glyph = idx;
                break;
            }
        }
        if last_end_glyph >= glyph_count {
            return text.to_owned();
        }
        let glyph_range = objc2_foundation::NSRange::new(0, last_end_glyph);
        let char_range: objc2_foundation::NSRange = msg_send![
            &manager,
            characterRangeForGlyphRange: glyph_range,
            actualGlyphRange: std::ptr::null_mut::<objc2_foundation::NSRange>()
        ];
        let sub: Retained<NSString> = msg_send![&*ns_str, substringWithRange: char_range];
        let trimmed = sub.to_string().trim_end().to_owned();
        if trimmed.is_empty() {
            text.to_owned()
        } else {
            format!("{trimmed}…")
        }
    }
}

/// Shrinks the font (to 55%, at least 11pt) before cutting text off with `…`. The text never gets
/// taller than `max_lines` lines of the original size or than `height`.
pub fn fit_text(
    text: &str,
    font_name: &str,
    size: f64,
    width: f64,
    height: f64,
    max_lines: usize,
) -> (Retained<NSFont>, String) {
    let line_height = |font: &NSFont| -> f64 {
        let manager = NSLayoutManager::new();
        let h: f64 = unsafe { msg_send![&manager, defaultLineHeightForFont: font] };
        h.max(1.0)
    };
    let smallest = (size * 0.55).max(11.0).min(size);
    let mut current = size;
    let mut font = ns_font(font_name, current);
    let budget = height.min(max_lines as f64 * line_height(&font)) + 0.5;
    loop {
        let fitting = ((budget / line_height(&font)) as usize).max(1);
        if current <= smallest || count_wrapped_lines(text, &font, width) <= fitting {
            let fitted = truncate_to_max_lines(text, &font, width, fitting);
            return (font, fitted);
        }
        current = (current - 1.0).max(smallest);
        font = ns_font(font_name, current);
    }
}

/// Builds an NSAttributedString with font, color, and alignment for crisp CoreText drawing.
pub fn make_attributed_string(
    text: &str,
    font: &NSFont,
    color: &NSColor,
    align: NSTextAlignment,
) -> Retained<NSAttributedString> {
    unsafe {
        let paragraph = NSMutableParagraphStyle::new();
        paragraph.setAlignment(align);
        let keys: [&NSString; 3] = [
            NSFontAttributeName,
            NSForegroundColorAttributeName,
            NSParagraphStyleAttributeName,
        ];
        let vals: [&objc2::runtime::AnyObject; 3] = [
            &*(font as *const NSFont as *const objc2::runtime::AnyObject),
            &*(color as *const NSColor as *const objc2::runtime::AnyObject),
            &*(&*paragraph as *const NSMutableParagraphStyle as *const objc2::runtime::AnyObject),
        ];
        let attrs = NSDictionary::from_slices(&keys, &vals);
        let ns_str = NSString::from_str(text);
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &ns_str,
            Some(&attrs),
        )
    }
}

/// Native macOS clipboard copy via `NSPasteboard::generalPasteboard`.
pub fn copy_text_to_clipboard(text: &str) -> bool {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    let ns_str = NSString::from_str(text);
    unsafe { pb.setString_forType(&ns_str, NSPasteboardTypeString) }
}

/// Native macOS `NSOpenPanel` directory picker (100% pure Rust/AppKit, no `osascript`).
pub fn pick_folder_native(mtm: MainThreadMarker, lang: UiLang) -> Option<String> {
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setAllowsMultipleSelection(false);
    panel.setCanCreateDirectories(true);
    let prompt = NSString::from_str(tr(lang, "선택", "選択", "Choose"));
    panel.setPrompt(Some(&prompt));
    let msg = NSString::from_str(tr(
        lang,
        "기록을 저장할 폴더를 선택하세요",
        "記録を保存するフォルダを選択してください",
        "Choose a folder to save recordings",
    ));
    panel.setMessage(Some(&msg));

    let resp = panel.runModal();
    if resp == NSModalResponseOK {
        panel
            .URL()
            .and_then(|url| url.path())
            .map(|s| s.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_shrinks_to_show_more_before_it_is_cut() {
        let list = |n: usize| (0..n).map(|i| format!("item {i}")).collect::<Vec<_>>().join("\n");
        let fit = |n: usize| fit_text(&list(n), "system", 20.0, 600.0, 200.0, 8);

        let (font, text) = fit(5);
        assert_eq!((font.pointSize(), text), (20.0, list(5)));
        let (font, text) = fit(12);
        assert!(font.pointSize() < 20.0 && font.pointSize() >= 11.0);
        assert_eq!(text, list(12));
        let (font, text) = fit(60);
        assert_eq!(font.pointSize(), 11.0);
        assert!(text.ends_with('…') && text.lines().count() > 8);
    }
}
