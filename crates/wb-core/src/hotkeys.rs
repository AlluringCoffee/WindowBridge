//! Editable hotkey table (`chord -> action (+ target)`), parser, formatter and conflict detector
//! (`ROADMAP-universal.md §6`).

use crate::input_router::hid_from_key;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use wb_proto::{Edge, Mods};

/// USB HID keyboard usages (page `0x07`) used by default hotkeys and key recorder.
pub const HID_A: u16 = 0x04;
pub const HID_L: u16 = 0x0F;
pub const HID_M: u16 = 0x10;
pub const HID_P: u16 = 0x13;
pub const HID_V: u16 = 0x19;
pub const HID_1: u16 = 0x1E; // 1..=8 are 0x1E..=0x25, 9 is 0x26, 0 is 0x27
pub const HID_BACKSPACE: u16 = 0x2A;
pub const HID_TAB: u16 = 0x2B;
pub const HID_HOME: u16 = 0x4A;
pub const HID_PAGE_UP: u16 = 0x4B;
pub const HID_END: u16 = 0x4D;
pub const HID_PAGE_DOWN: u16 = 0x4E;
pub const HID_RIGHT: u16 = 0x4F;
pub const HID_LEFT: u16 = 0x50;
pub const HID_DOWN: u16 = 0x51;
pub const HID_UP: u16 = 0x52;

/// One keyboard chord: non-empty modifiers + one non-modifier HID usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyChord {
    pub mods: Mods,
    pub hid: u16,
}

impl KeyChord {
    pub fn is_valid(&self) -> bool {
        !self.mods.is_empty() && self.hid != 0 && !(0xE0..=0xE7).contains(&self.hid)
    }

    /// Canonical display string (`Win+Alt+Shift+Left` on Windows, `Meta+Alt+Shift+Left` on Linux).
    pub fn format(&self, linux_names: bool) -> String {
        let mut parts = Vec::new();
        if self.mods.contains(Mods::META) {
            parts.push(if linux_names { "Meta" } else { "Win" });
        }
        if self.mods.contains(Mods::CTRL) {
            parts.push("Ctrl");
        }
        if self.mods.contains(Mods::ALT) {
            parts.push("Alt");
        }
        if self.mods.contains(Mods::SHIFT) {
            parts.push("Shift");
        }
        parts.push(hid_label(self.hid));
        parts.join("+")
    }

    /// Parse a canonical or user-written chord string (`"Win+Shift+Alt+1"`, `"Ctrl+Alt+Left"`).
    pub fn parse(text: &str) -> Result<KeyChord, String> {
        let mut mods = Mods::empty();
        let mut hid = None;
        for raw in text.split('+').map(str::trim) {
            if raw.is_empty() {
                return Err("empty token in key chord".into());
            }
            match raw.to_ascii_lowercase().as_str() {
                "win" | "super" | "meta" => mods |= Mods::META,
                "ctrl" | "control" => mods |= Mods::CTRL,
                "alt" => mods |= Mods::ALT,
                "shift" => mods |= Mods::SHIFT,
                other => {
                    let h = parse_hid_name(other).ok_or_else(|| format!("unknown key {raw:?}"))?;
                    if hid.replace(h).is_some() {
                        return Err("chord may only contain one main key".into());
                    }
                }
            }
        }
        let hid = hid.ok_or_else(|| "chord needs a non-modifier key".to_string())?;
        if mods.is_empty() {
            return Err("chord needs at least one modifier (Win/Meta, Ctrl, Alt, Shift)".into());
        }
        Ok(KeyChord { mods, hid })
    }
}

/// Every configurable shortcut action in Phase 3 (`ROADMAP-universal.md §6`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HotkeyAction {
    SendDirection { edge: Edge },
    SendComputer { slot: u8 },
    BringWindowBack,
    BringAllBack,
    JumpPointer { slot: u8 },
    JumpPointerHome,
    LockCursorToggle,
    PauseSharingToggle,
    SendClipboardNow,
    NextComputer,
    PrevComputer,
    ShowMap,
    Panic,
}

impl HotkeyAction {
    pub fn label(&self) -> String {
        match self {
            Self::SendDirection { edge } => format!("Send window {:?}", edge).to_string(),
            Self::SendComputer { slot } => format!("Send window to computer {slot}"),
            Self::BringWindowBack => "Bring newest window back".into(),
            Self::BringAllBack => "Bring all windows back".into(),
            Self::JumpPointer { slot } => format!("Jump pointer to computer {slot}"),
            Self::JumpPointerHome => "Jump pointer home".into(),
            Self::LockCursorToggle => "Lock pointer to this screen (games)".into(),
            Self::PauseSharingToggle => "Pause / resume sharing".into(),
            Self::SendClipboardNow => "Send clipboard now".into(),
            Self::NextComputer => "Jump pointer to next computer".into(),
            Self::PrevComputer => "Jump pointer to previous computer".into(),
            Self::ShowMap => "Identify / show screen map".into(),
            Self::Panic => "Panic (return every window & release all keys)".into(),
        }
    }
}

/// One row of the hotkey table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyBinding {
    pub chord: KeyChord,
    pub action: HotkeyAction,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// Default Phase 3 hotkey table (`ROADMAP-universal.md §6`), parameterised by `send_mods`
/// (default `Win+Shift+Alt`).
pub fn default_bindings(send_mods: Mods) -> Vec<HotkeyBinding> {
    let send_mods = if send_mods.is_empty() {
        Mods::META | Mods::SHIFT | Mods::ALT
    } else {
        send_mods
    };
    let jump_mods = if send_mods == (Mods::CTRL | Mods::ALT) {
        Mods::META | Mods::CTRL | Mods::ALT
    } else {
        Mods::CTRL | Mods::ALT
    };
    let b = |mods, hid, action| HotkeyBinding {
        chord: KeyChord { mods, hid },
        action,
        enabled: true,
    };
    let mut out = vec![
        b(
            send_mods,
            HID_LEFT,
            HotkeyAction::SendDirection { edge: Edge::Left },
        ),
        b(
            send_mods,
            HID_RIGHT,
            HotkeyAction::SendDirection { edge: Edge::Right },
        ),
        b(
            send_mods,
            HID_UP,
            HotkeyAction::SendDirection { edge: Edge::Top },
        ),
        b(
            send_mods,
            HID_DOWN,
            HotkeyAction::SendDirection { edge: Edge::Bottom },
        ),
        b(send_mods, HID_END, HotkeyAction::JumpPointerHome),
        b(send_mods, HID_HOME, HotkeyAction::BringAllBack),
        b(send_mods, HID_L, HotkeyAction::LockCursorToggle),
        b(send_mods, HID_P, HotkeyAction::PauseSharingToggle),
        b(send_mods, HID_V, HotkeyAction::SendClipboardNow),
        b(send_mods, HID_M, HotkeyAction::ShowMap),
        b(send_mods, HID_BACKSPACE, HotkeyAction::Panic),
    ];
    for slot in 1u8..=8 {
        let hid = HID_1 + u16::from(slot - 1);
        out.push(b(send_mods, hid, HotkeyAction::SendComputer { slot }));
        out.push(b(jump_mods, hid, HotkeyAction::JumpPointer { slot }));
    }
    out
}

/// Indices `(first_row, duplicate_row, chord)` of any enabled bindings sharing the same chord.
pub fn detect_conflicts(bindings: &[HotkeyBinding]) -> Vec<(usize, usize, KeyChord)> {
    let mut seen: HashMap<KeyChord, usize> = HashMap::new();
    let mut conflicts = Vec::new();
    for (i, b) in bindings.iter().enumerate() {
        if !b.enabled {
            continue;
        }
        if let Some(&prev) = seen.get(&b.chord) {
            conflicts.push((prev, i, b.chord));
        } else {
            seen.insert(b.chord, i);
        }
    }
    conflicts
}

pub fn hid_label(hid: u16) -> &'static str {
    match hid {
        0x04 => "A",
        0x05 => "B",
        0x06 => "C",
        0x07 => "D",
        0x08 => "E",
        0x09 => "F",
        0x0A => "G",
        0x0B => "H",
        0x0C => "I",
        0x0D => "J",
        0x0E => "K",
        0x0F => "L",
        0x10 => "M",
        0x11 => "N",
        0x12 => "O",
        0x13 => "P",
        0x14 => "Q",
        0x15 => "R",
        0x16 => "S",
        0x17 => "T",
        0x18 => "U",
        0x19 => "V",
        0x1A => "W",
        0x1B => "X",
        0x1C => "Y",
        0x1D => "Z",
        0x1E => "1",
        0x1F => "2",
        0x20 => "3",
        0x21 => "4",
        0x22 => "5",
        0x23 => "6",
        0x24 => "7",
        0x25 => "8",
        0x26 => "9",
        0x27 => "0",
        0x28 => "Enter",
        0x29 => "Escape",
        0x2A => "Backspace",
        0x2B => "Tab",
        0x2C => "Space",
        0x3A => "F1",
        0x3B => "F2",
        0x3C => "F3",
        0x3D => "F4",
        0x3E => "F5",
        0x3F => "F6",
        0x40 => "F7",
        0x41 => "F8",
        0x42 => "F9",
        0x43 => "F10",
        0x44 => "F11",
        0x45 => "F12",
        0x4A => "Home",
        0x4B => "PageUp",
        0x4C => "Delete",
        0x4D => "End",
        0x4E => "PageDown",
        0x4F => "Right",
        0x50 => "Left",
        0x51 => "Down",
        0x52 => "Up",
        _ => "Key",
    }
}

pub fn parse_hid_name(lower: &str) -> Option<u16> {
    if lower.len() == 1 {
        let b = lower.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return Some(0x04 + u16::from(b - b'a'));
        }
        if (b'1'..=b'9').contains(&b) {
            return Some(0x1E + u16::from(b - b'1'));
        }
        if b == b'0' {
            return Some(0x27);
        }
    }
    Some(match lower {
        "left" => HID_LEFT,
        "right" => HID_RIGHT,
        "up" => HID_UP,
        "down" => HID_DOWN,
        "end" => HID_END,
        "home" => HID_HOME,
        "backspace" | "bksp" => HID_BACKSPACE,
        "tab" => HID_TAB,
        "enter" | "return" => 0x28,
        "esc" | "escape" => 0x29,
        "space" => 0x2C,
        "delete" | "del" => 0x4C,
        "pageup" | "pgup" => HID_PAGE_UP,
        "pagedown" | "pgdn" => HID_PAGE_DOWN,
        "f1" => 0x3A,
        "f2" => 0x3B,
        "f3" => 0x3C,
        "f4" => 0x3D,
        "f5" => 0x3E,
        "f6" => 0x3F,
        "f7" => 0x40,
        "f8" => 0x41,
        "f9" => 0x42,
        "f10" => 0x43,
        "f11" => 0x44,
        "f12" => 0x45,
        _ => {
            // Fall back to Win32 VK helper if a numeric VK was passed.
            let vk: u8 = lower.strip_prefix("vk")?.parse().ok()?;
            hid_from_key(vk, 0, false)?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_have_zero_conflicts_and_round_trip() {
        let defs = default_bindings(Mods::META | Mods::SHIFT | Mods::ALT);
        assert!(detect_conflicts(&defs).is_empty());
        for b in &defs {
            assert!(b.chord.is_valid());
            let s = b.chord.format(false);
            assert_eq!(KeyChord::parse(&s).unwrap(), b.chord, "{s}");
            let sl = b.chord.format(true);
            assert_eq!(KeyChord::parse(&sl).unwrap(), b.chord, "{sl}");
        }
    }

    #[test]
    fn conflict_detector_reports_duplicate_enabled_chords_only() {
        let mut defs = default_bindings(Mods::META | Mods::SHIFT | Mods::ALT);
        defs.push(HotkeyBinding {
            chord: defs[0].chord,
            action: HotkeyAction::NextComputer,
            enabled: true,
        });
        assert_eq!(detect_conflicts(&defs).len(), 1);
        defs.last_mut().unwrap().enabled = false;
        assert!(detect_conflicts(&defs).is_empty());
    }
}
