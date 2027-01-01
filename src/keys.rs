//! Hotkey representation shared by the config file, the daemon's input thread and the UI.
//!
//! A key is a Windows virtual-key code, plus `EXT` for the one key that VK codes cannot tell apart
//! on their own (Numpad Enter). Mouse side buttons use their real VK codes (`VK_XBUTTON1/2`).

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use std::{fmt, str::FromStr};

pub const EXT: u16 = 0x100;
pub const VK_MBUTTON: u16 = 0x04;
pub const VK_XBUTTON1: u16 = 0x05;
pub const VK_XBUTTON2: u16 = 0x06;
pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_LCONTROL: u16 = 0xA2;
pub const VK_RCONTROL: u16 = 0xA3;
pub const VK_LMENU: u16 = 0xA4;
pub const VK_RMENU: u16 = 0xA5;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;
pub const NUMPAD_ENTER: u16 = EXT | 0x0D;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub key: u16,
}

const NAMED: &[(u16, &str)] = &[
    (VK_MBUTTON, "MouseMiddle"),
    (VK_XBUTTON1, "MouseX1"),
    (VK_XBUTTON2, "MouseX2"),
    (0x08, "Backspace"),
    (0x09, "Tab"),
    (0x0D, "Enter"),
    (NUMPAD_ENTER, "NumEnter"),
    (0x13, "Pause"),
    (0x14, "CapsLock"),
    (0x1B, "Esc"),
    (0x20, "Space"),
    (0x21, "PageUp"),
    (0x22, "PageDown"),
    (0x23, "End"),
    (0x24, "Home"),
    (0x25, "Left"),
    (0x26, "Up"),
    (0x27, "Right"),
    (0x28, "Down"),
    (0x2C, "PrintScreen"),
    (0x2D, "Insert"),
    (0x2E, "Delete"),
    (0x5D, "Menu"),
    (0x6A, "Num*"),
    (0x6B, "NumPlus"),
    (0x6D, "Num-"),
    (0x6E, "Num."),
    (0x6F, "Num/"),
    (0x90, "NumLock"),
    (0x91, "ScrollLock"),
    (VK_LSHIFT, "LShift"),
    (VK_RSHIFT, "RShift"),
    (VK_LCONTROL, "LCtrl"),
    (VK_RCONTROL, "RCtrl"),
    (VK_LMENU, "LAlt"),
    (VK_RMENU, "RAlt"),
    (VK_LWIN, "LWin"),
    (VK_RWIN, "RWin"),
    (0xBA, "Semicolon"),
    (0xBB, "Equals"),
    (0xBC, "Comma"),
    (0xBD, "Minus"),
    (0xBE, "Period"),
    (0xBF, "Slash"),
    (0xC0, "Backtick"),
    (0xDB, "LBracket"),
    (0xDC, "Backslash"),
    (0xDD, "RBracket"),
    (0xDE, "Quote"),
    (0xE2, "Oem102"),
];

pub fn key_name(key: u16) -> String {
    if let Some((_, n)) = NAMED.iter().find(|(k, _)| *k == key) {
        return (*n).to_string();
    }
    match key {
        0x30..=0x39 | 0x41..=0x5A => char::from(key as u8).to_string(),
        0x60..=0x69 => format!("Num{}", key - 0x60),
        0x70..=0x87 => format!("F{}", key - 0x6F),
        _ => format!("VK{key:03X}"),
    }
}

pub fn key_from_name(s: &str) -> Option<u16> {
    if let Some((k, _)) = NAMED.iter().find(|(_, n)| n.eq_ignore_ascii_case(s)) {
        return Some(*k);
    }
    let up = s.to_ascii_uppercase();
    let b = up.as_bytes();
    if b.len() == 1 && b[0].is_ascii_alphanumeric() {
        return Some(u16::from(b[0]));
    }
    if let Some(h) = up.strip_prefix("VK") {
        return u16::from_str_radix(h, 16).ok().filter(|k| *k > 0 && *k < 0x200);
    }
    if let Some(n) = up.strip_prefix("NUM").and_then(|n| n.parse::<u16>().ok()) {
        return (n <= 9).then_some(0x60 + n);
    }
    if let Some(n) = up.strip_prefix('F').and_then(|n| n.parse::<u16>().ok()) {
        return (1..=24).contains(&n).then_some(0x6F + n);
    }
    None
}

pub fn is_modifier(key: u16) -> bool {
    matches!(key, VK_LSHIFT..=VK_RMENU | VK_LWIN | VK_RWIN)
}

impl Hotkey {
    pub fn is_mouse(&self) -> bool {
        matches!(self.key, VK_MBUTTON | VK_XBUTTON1 | VK_XBUTTON2)
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (on, n) in [(self.ctrl, "Ctrl"), (self.alt, "Alt"), (self.shift, "Shift"), (self.win, "Win")] {
            if on {
                write!(f, "{n}+")?;
            }
        }
        f.write_str(&key_name(self.key))
    }
}

impl FromStr for Hotkey {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let mut hk = Hotkey::default();
        for part in s.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" => hk.ctrl = true,
                "alt" => hk.alt = true,
                "shift" => hk.shift = true,
                "win" => hk.win = true,
                _ if hk.key != 0 => return Err(format!("more than one key in hotkey '{s}'")),
                _ => hk.key = key_from_name(part).ok_or_else(|| format!("unknown key '{part}' in hotkey '{s}'"))?,
            }
        }
        if hk.key == 0 { Err(format!("hotkey '{s}' has no key")) } else { Ok(hk) }
    }
}

impl Serialize for Hotkey {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for Hotkey {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_name_round_trips() {
        for key in (1u16..0xFF).chain([NUMPAD_ENTER]) {
            let n = key_name(key);
            assert_eq!(key_from_name(&n), Some(key), "{n}");
        }
    }

    #[test]
    fn hotkey_round_trips_and_rejects_garbage() {
        for s in ["Ctrl+F8", "Ctrl+Alt+Shift+Win+F24", "MouseX2", "Alt+NumEnter", "Num*", "NumPlus", "Shift+Num7"] {
            assert_eq!(s.parse::<Hotkey>().unwrap().to_string(), s);
        }
        assert!("Ctrl".parse::<Hotkey>().is_err());
        assert!("A+B".parse::<Hotkey>().is_err());
        assert!("Ctrl+Nope".parse::<Hotkey>().is_err());
    }
}
