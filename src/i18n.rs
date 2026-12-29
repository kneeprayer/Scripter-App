//! Internationalization (Korean / Japanese / English) with macOS system locale auto-detection.

use objc2_foundation::NSLocale;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLang {
    Ko,
    Ja,
    En,
}

impl UiLang {
    pub fn resolve(pref: &str) -> Self {
        match pref {
            "ko" => Self::Ko,
            "ja" => Self::Ja,
            "en" => Self::En,
            _ => detect_system_lang(),
        }
    }

    pub fn native_name(self) -> &'static str {
        match self {
            Self::Ko => "한국어",
            Self::Ja => "日本語",
            Self::En => "English",
        }
    }
}

/// Detects preferred UI language from macOS System Settings (`NSLocale.preferredLanguages`).
pub fn detect_system_lang() -> UiLang {
    let langs = NSLocale::preferredLanguages();
    for i in 0..langs.count() {
        let code = langs.objectAtIndex(i).to_string().to_ascii_lowercase();
        if code.starts_with("ko") {
            return UiLang::Ko;
        }
        if code.starts_with("ja") {
            return UiLang::Ja;
        }
        if code.starts_with("en") {
            return UiLang::En;
        }
    }
    UiLang::En
}

/// Returns the localized string for `(ko, ja, en)`.
#[inline]
pub fn tr(lang: UiLang, ko: &'static str, ja: &'static str, en: &'static str) -> &'static str {
    match lang {
        UiLang::Ko => ko,
        UiLang::Ja => ja,
        UiLang::En => en,
    }
}

pub fn audio_source_label(lang: UiLang, code: &str) -> &'static str {
    match code {
        "mic" => tr(lang, "마이크만", "マイクのみ", "Microphone Only"),
        "both" => tr(lang, "PC 재생음 + 마이크", "PC再生音 + マイク", "PC Audio + Mic"),
        _ => tr(lang, "PC 재생음 (루프백)", "PC再生音 (ループバック)", "PC Audio (Loopback)"),
    }
}

pub fn audio_source_long_label(lang: UiLang, code: &str) -> &'static str {
    match code {
        "mic" => tr(lang, "마이크만", "マイクのみ", "Microphone Only"),
        "both" => tr(
            lang,
            "PC 재생음 + 마이크 동시 인식",
            "PC再生音 + マイク同時認識",
            "PC Audio + Microphone (Mixed)",
        ),
        _ => tr(
            lang,
            "PC 재생음 (루프백 · 화상회의 / 비디오 스트리밍)",
            "PC再生音 (ループバック・会議 / 動画配信)",
            "PC Audio (Loopback · Meetings / Streaming)",
        ),
    }
}

pub fn stt_lang_label(lang: UiLang, code: &str) -> &'static str {
    match code {
        "ko" => tr(lang, "한국어", "韓国語", "Korean"),
        "ja" => tr(lang, "일본어", "日本語", "Japanese"),
        "en" => tr(lang, "영어", "英語", "English"),
        _ => tr(lang, "자동", "自動", "Auto"),
    }
}

pub fn target_lang_label(lang: UiLang, code: &str) -> &'static str {
    match code {
        "ko" => tr(lang, "한국어", "韓国語", "Korean"),
        "ja" => tr(lang, "일본어", "日本語", "Japanese"),
        "en" => tr(lang, "영어", "英語", "English"),
        _ => tr(
            lang,
            "자동 (한→일 / 일·영→한)",
            "自動 (韓→日 / 日・英→韓)",
            "Auto (KO→JA / JA·EN→KO)",
        ),
    }
}

pub fn position_preset_label(lang: UiLang, key: &str) -> &'static str {
    match key {
        "top" => tr(lang, "위", "上", "Top"),
        "center" => tr(lang, "중앙", "中央", "Center"),
        "left" => tr(lang, "왼쪽", "左", "Left"),
        "right" => tr(lang, "오른쪽", "右", "Right"),
        _ => tr(lang, "아래", "下", "Bottom"),
    }
}

#[allow(dead_code)]
pub fn position_preset_menu_label(lang: UiLang, key: &str) -> &'static str {
    match key {
        "top" => tr(lang, "위 (상단 20%)", "上 (上部20%)", "Top (Upper 20%)"),
        "center" => tr(lang, "중앙", "中央", "Center"),
        "left" => tr(lang, "왼쪽", "左", "Left"),
        "right" => tr(lang, "오른쪽", "右", "Right"),
        _ => tr(lang, "아래 (하단 20%)", "下 (下部20%)", "Bottom (Lower 20%)"),
    }
}

pub fn bg_preset_label(lang: UiLang, hex: &str) -> &'static str {
    match hex {
        "#ffffff" => tr(lang, "화이트", "ホワイト", "White"),
        "#00b140" => tr(lang, "크로마 그린", "クロマグリーン", "Chroma Green"),
        "#0047bb" => tr(lang, "크로마 블루", "クロマブルー", "Chroma Blue"),
        _ => tr(lang, "블랙", "ブラック", "Black"),
    }
}

pub fn system_ui_lang_option_label(lang: UiLang) -> String {
    let sys = detect_system_lang();
    match lang {
        UiLang::Ko => format!("시스템 설정 ({})", sys.native_name()),
        UiLang::Ja => format!("システム設定 ({})", sys.native_name()),
        UiLang::En => format!("System Default ({})", sys.native_name()),
    }
}

pub fn loopback_device_display(lang: UiLang, id: &str, fallback_label: &str) -> String {
    if id == "system" {
        return tr(
            lang,
            "전체 시스템 오디오 (macOS 내장 루프백)",
            "システム音声全体 (macOS内蔵ループバック)",
            "All System Audio (macOS Built-in Loopback)",
        )
        .to_owned();
    }
    if let Some(rest) = fallback_label.strip_prefix("출력 루프백 · ") {
        let prefix = tr(lang, "출력 루프백 · ", "出力ループバック · ", "Output Loopback · ");
        return format!("{prefix}{rest}");
    }
    if let Some(rest) = fallback_label.strip_prefix("입력 루프백 장치 · ") {
        let prefix = tr(
            lang,
            "입력 루프백 장치 · ",
            "入力ループバック · ",
            "Input Loopback · ",
        );
        return format!("{prefix}{rest}");
    }
    fallback_label.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_explicit_and_system_langs() {
        assert_eq!(UiLang::resolve("ko"), UiLang::Ko);
        assert_eq!(UiLang::resolve("ja"), UiLang::Ja);
        assert_eq!(UiLang::resolve("en"), UiLang::En);
        let _ = UiLang::resolve("system");
    }
}
