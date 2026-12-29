//! Global keyboard shortcut registration & live rebinding via `global-hotkey`.

use std::collections::HashMap;

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::prefs::ShortcutPrefs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    ToggleMic,
    Clear,
    ToggleTranslate,
    ToggleHide,
    ToggleRecord,
    CycleStt,
    CycleTarget,
    ToggleEdit,
    ToggleOcr,
    EditOcrCapture,
    ToggleFloating,
}

pub struct HotkeyManager {
    manager: Option<GlobalHotKeyManager>,
    registered: Vec<HotKey>,
    id_map: HashMap<u32, HotkeyAction>,
}

impl HotkeyManager {
    pub fn new() -> Self {
        Self {
            manager: GlobalHotKeyManager::new().ok(),
            registered: Vec::new(),
            id_map: HashMap::new(),
        }
    }

    pub fn rebind(&mut self, prefs: &ShortcutPrefs) {
        let Some(ref mgr) = self.manager else {
            return;
        };
        if !self.registered.is_empty() {
            let _ = mgr.unregister_all(&self.registered);
            self.registered.clear();
            self.id_map.clear();
        }

        let specs = [
            (prefs.toggle_mic.as_str(), HotkeyAction::ToggleMic),
            (prefs.clear.as_str(), HotkeyAction::Clear),
            (prefs.toggle_translate.as_str(), HotkeyAction::ToggleTranslate),
            (prefs.toggle_hide.as_str(), HotkeyAction::ToggleHide),
            (prefs.toggle_record.as_str(), HotkeyAction::ToggleRecord),
            (prefs.cycle_stt.as_str(), HotkeyAction::CycleStt),
            (prefs.cycle_target.as_str(), HotkeyAction::CycleTarget),
            ("CmdOrCtrl+Shift+E", HotkeyAction::ToggleEdit),
            (prefs.toggle_ocr.as_str(), HotkeyAction::ToggleOcr),
            (prefs.edit_ocr_capture.as_str(), HotkeyAction::EditOcrCapture),
            (prefs.toggle_floating.as_str(), HotkeyAction::ToggleFloating),
        ];

        for (accel, action) in specs {
            if let Some(hk) = parse_hotkey(accel)
                && mgr.register(hk).is_ok()
            {
                self.id_map.insert(hk.id(), action);
                self.registered.push(hk);
            }
        }
    }

    pub fn poll_actions(&self) -> Vec<HotkeyAction> {
        let mut actions = Vec::new();
        let rx = GlobalHotKeyEvent::receiver();
        while let Ok(ev) = rx.try_recv() {
            if ev.state == HotKeyState::Pressed
                && let Some(&action) = self.id_map.get(&ev.id)
            {
                actions.push(action);
            }
        }
        actions
    }
}

pub fn parse_hotkey(accel: &str) -> Option<HotKey> {
    let mut mods = Modifiers::empty();
    let mut key_code: Option<Code> = None;

    for raw in accel.split('+') {
        let tok = raw.trim();
        match tok.to_ascii_lowercase().as_str() {
            "cmdorctrl" | "commandorcontrol" | "cmd" | "command" | "super" | "meta" => {
                mods |= Modifiers::META;
            }
            "shift" => mods |= Modifiers::SHIFT,
            "alt" | "option" => mods |= Modifiers::ALT,
            "ctrl" | "control" => mods |= Modifiers::CONTROL,
            other => {
                key_code = parse_code(other);
            }
        }
    }

    let code = key_code?;
    Some(HotKey::new(
        if mods.is_empty() { None } else { Some(mods) },
        code,
    ))
}

fn parse_code(s: &str) -> Option<Code> {
    Some(match s {
        "a" => Code::KeyA,
        "b" => Code::KeyB,
        "c" => Code::KeyC,
        "d" => Code::KeyD,
        "e" => Code::KeyE,
        "f" => Code::KeyF,
        "g" => Code::KeyG,
        "h" => Code::KeyH,
        "i" => Code::KeyI,
        "j" => Code::KeyJ,
        "k" => Code::KeyK,
        "l" => Code::KeyL,
        "m" => Code::KeyM,
        "n" => Code::KeyN,
        "o" => Code::KeyO,
        "p" => Code::KeyP,
        "q" => Code::KeyQ,
        "r" => Code::KeyR,
        "s" => Code::KeyS,
        "t" => Code::KeyT,
        "u" => Code::KeyU,
        "v" => Code::KeyV,
        "w" => Code::KeyW,
        "x" => Code::KeyX,
        "y" => Code::KeyY,
        "z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        "f1" => Code::F1,
        "f2" => Code::F2,
        "f3" => Code::F3,
        "f4" => Code::F4,
        "f5" => Code::F5,
        "f6" => Code::F6,
        "f7" => Code::F7,
        "f8" => Code::F8,
        "f9" => Code::F9,
        "f10" => Code::F10,
        "f11" => Code::F11,
        "f12" => Code::F12,
        "space" => Code::Space,
        "," | "comma" => Code::Comma,
        "." | "period" => Code::Period,
        "/" | "slash" => Code::Slash,
        "-" | "minus" => Code::Minus,
        "=" | "equal" => Code::Equal,
        "[" | "bracketleft" => Code::BracketLeft,
        "]" | "bracketright" => Code::BracketRight,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_shortcuts() {
        let p = ShortcutPrefs::default();
        assert!(parse_hotkey(&p.toggle_mic).is_some());
        assert!(parse_hotkey(&p.clear).is_some());
        assert!(parse_hotkey(&p.toggle_translate).is_some());
        assert!(parse_hotkey(&p.toggle_hide).is_some());
        assert!(parse_hotkey(&p.toggle_record).is_some());
        assert!(parse_hotkey(&p.cycle_stt).is_some());
        assert!(parse_hotkey(&p.cycle_target).is_some());
    }
}
