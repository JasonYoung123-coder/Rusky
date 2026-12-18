//! 快捷键：别名归一、校验、Windows 虚拟键码，以及把一个组合键拆成按下/松开序列。
//! 移植自 Opensky 的 app/commands.js 与 app/native.js（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）。

use std::sync::LazyLock;

use anyhow::{bail, Result};
use regex::Regex;

/// 模型和人对同一个键有很多叫法，统一成驱动认识的写法
const ALIASES: &[(&str, &str)] = &[
    ("control", "ctrl"), ("ctl", "ctrl"),
    ("cmd", "primary"), ("command", "primary"),
    ("win", "meta"), ("windows", "meta"), ("super", "meta"), ("os", "meta"), ("gui", "meta"),
    ("option", "alt"), ("opt", "alt"),
    ("return", "enter"), ("cr", "enter"),
    ("esc", "escape"), ("del", "delete"), ("bs", "backspace"),
    ("spacebar", "space"), ("space bar", "space"),
    ("arrowup", "up"), ("arrow_up", "up"), ("arrow up", "up"),
    ("arrowdown", "down"), ("arrow_down", "down"), ("arrow down", "down"),
    ("arrowleft", "left"), ("arrow_left", "left"), ("arrow left", "left"),
    ("arrowright", "right"), ("arrow_right", "right"), ("arrow right", "right"),
    ("pgup", "pageup"), ("page_up", "pageup"), ("page up", "pageup"), ("prior", "pageup"),
    ("pgdn", "pagedown"), ("page_down", "pagedown"), ("page down", "pagedown"), ("next", "pagedown"),
    ("equal", "="), ("equals", "="), ("minus", "-"), ("dash", "-"), ("hyphen", "-"),
    ("comma", ","), ("period", "."), ("dot", "."), ("slash", "/"), ("forwardslash", "/"),
    ("bracketleft", "["), ("leftbracket", "["), ("bracketright", "]"), ("rightbracket", "]"),
];

static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static AROUND_PLUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\+\s*").unwrap());
/// 每个驱动都接受的组合键
pub static CHORD_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:primary|ctrl|alt|shift|meta)\s*\+\s*){0,4}(?:[a-z0-9,./=\[\]-]|space|enter|tab|escape|backspace|delete|home|end|left|right|up|down|pageup|pagedown)$").unwrap()
});

/// 归一化组合键。空的部分会原样保留，这样 "+delete"、"ctrl++a" 之后会被校验拒绝，而不是被悄悄丢掉。
pub fn normalize_shortcut(value: &str) -> String {
    let lower = value.to_lowercase();
    let collapsed = SPACES.replace_all(&lower, " ");
    let trimmed = collapsed.trim();
    let joined = AROUND_PLUS.replace_all(trimmed, "+");
    joined
        .split('+')
        .map(|part| ALIASES.iter().find(|(a, _)| *a == part).map(|(_, c)| *c).unwrap_or(part))
        .collect::<Vec<_>>()
        .join("+")
}

/// Windows 虚拟键码
pub fn vk(key: &str) -> Option<u16> {
    let code = match key {
        "enter" => 13, "tab" => 9, "space" => 32, "escape" => 27, "backspace" => 8, "delete" => 46,
        "left" => 37, "right" => 39, "down" => 40, "up" => 38, "home" => 36, "end" => 35,
        "pageup" => 33, "pagedown" => 34,
        "primary" | "ctrl" => 17, "shift" => 16, "alt" => 18, "meta" => 91,
        "-" => 189, "=" => 187, "," => 188, "." => 190, "/" => 191, "[" => 219, "]" => 221,
        k if k.len() == 1 => {
            let c = k.as_bytes()[0];
            match c {
                b'a'..=b'z' => 65 + (c - b'a') as u16,
                b'0'..=b'9' => 48 + (c - b'0') as u16,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(code)
}

fn modifier(key: &str) -> bool {
    matches!(key, "primary" | "meta" | "shift" | "ctrl" | "alt")
}

/// Page Up 到方向键、Delete 和小键盘共用扫描码。不带扩展标志的话，开着 Num Lock 时 Windows 会在它们前后松开 Shift。
pub fn extended(vk: u16) -> bool {
    matches!(vk, 33..=40 | 46)
}

pub const KEYEVENTF_EXTENDEDKEY: u32 = 1;
pub const KEYEVENTF_KEYUP: u32 = 2;
pub const KEYEVENTF_UNICODE: u32 = 4;

/// 一个键盘事件：普通键填 vk，打字用的 Unicode 事件 vk 为 0、scan 是 UTF-16 码元
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub vk: u16,
    pub scan: u16,
    pub flags: u32,
}

/// 校验并拆出一个组合键的虚拟键码序列：最多 5 个键，除最后一个外都必须是修饰键
pub fn parse_chord(value: &str) -> Result<Vec<u16>> {
    let normalized = normalize_shortcut(value);
    let parts: Vec<&str> = normalized.split('+').collect();
    if parts.len() > 5 {
        bail!("不支持的快捷键：{value}");
    }
    let mut codes = Vec::with_capacity(parts.len());
    for (i, k) in parts.iter().enumerate() {
        let Some(code) = vk(k) else { bail!("不支持的快捷键：{value}") };
        if i < parts.len() - 1 && !modifier(k) {
            bail!("不支持的快捷键：{value}");
        }
        codes.push(code);
    }
    Ok(codes)
}

/// 按下一个组合键：依次按下，再倒序松开。中途发送失败也会把已按下的键松开。
pub fn press_chord(value: &str, send: &mut dyn FnMut(KeyEvent) -> Result<()>) -> Result<()> {
    let codes = parse_chord(value)?;
    let flags = |code: u16, up: bool| (if extended(code) { KEYEVENTF_EXTENDEDKEY } else { 0 }) | (if up { KEYEVENTF_KEYUP } else { 0 });
    let mut held: Vec<u16> = Vec::new();
    let mut result = Ok(());
    for &code in &codes {
        if let Err(e) = send(KeyEvent { vk: code, scan: 0, flags: flags(code, false) }) {
            result = Err(e);
            break;
        }
        held.push(code);
    }
    for &code in held.iter().rev() {
        let up = send(KeyEvent { vk: code, scan: 0, flags: flags(code, true) });
        if result.is_ok() {
            result = up;
        }
    }
    result
}

/// 把一段文字拆成 Unicode 键盘事件（每个 UTF-16 码元按下再松开）
pub fn unicode_events(text: &str) -> Vec<KeyEvent> {
    text.encode_utf16()
        .flat_map(|unit| {
            [false, true].map(|up| KeyEvent { vk: 0, scan: unit, flags: KEYEVENTF_UNICODE | if up { KEYEVENTF_KEYUP } else { 0 } })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(chord: &str) -> Vec<(u16, u32)> {
        let mut out = Vec::new();
        press_chord(chord, &mut |e| {
            out.push((e.vk, e.flags));
            Ok(())
        })
        .unwrap();
        out
    }

    #[test]
    fn aliases_map_onto_keys_every_driver_supports() {
        for (value, expected) in [
            ("control+return", "ctrl+enter"), ("Ctrl + Option + Del", "ctrl+alt+delete"), ("cmd+shift+p", "primary+shift+p"),
            ("win+r", "meta+r"), ("super+e", "meta+e"), ("opt+bs", "alt+backspace"), ("esc", "escape"), ("cr", "enter"),
            ("spacebar", "space"), ("Space Bar", "space"), ("option+arrowleft", "alt+left"), ("arrow_right", "right"),
            ("page_up", "pageup"), ("shift+pgdn", "shift+pagedown"), ("alt+prior", "alt+pageup"), ("next", "pagedown"),
            ("equal", "="), ("minus", "-"), ("dash", "-"), ("comma", ","), ("dot", "."), ("forwardslash", "/"),
            ("bracketleft", "["), ("rightbracket", "]"), ("Ctrl+Alt+T", "ctrl+alt+t"),
        ] {
            assert_eq!(normalize_shortcut(value), expected, "{value}");
            assert_eq!(normalize_shortcut(expected), expected, "{value}");
            assert!(CHORD_ONLY.is_match(expected), "{expected}");
        }
    }

    #[test]
    fn empty_components_stay_and_are_rejected() {
        for (value, normalized) in [
            ("+delete", "+delete"), ("ctrl++a", "ctrl++a"), ("ctrl+enter+", "ctrl+enter+"), ("ctrl++", "ctrl++"),
            ("primary + +", "primary++"), ("ctrl+shift++", "ctrl+shift++"), ("+", "+"), ("alt+", "alt+"), ("a+b", "a+b"),
        ] {
            assert_eq!(normalize_shortcut(value), normalized, "{value}");
            assert!(parse_chord(value).is_err(), "{value}");
        }
        for text in ["f5", "shift+", "ctrl+--help", "__proto__", "plus", "a+b+c+d+e+f"] {
            assert!(parse_chord(text).is_err(), "{text}");
        }
        assert!(parse_chord("shift").is_ok());
    }

    #[test]
    fn navigation_keys_are_extended_so_shift_survives_num_lock() {
        assert_eq!(events("shift+home"), [(16, 0), (36, 1), (36, 3), (16, 2)]);
        assert_eq!(events("ctrl+shift+left"), [(17, 0), (16, 0), (37, 1), (37, 3), (16, 2), (17, 2)]);
        for (name, code) in [("pageup", 33), ("pagedown", 34), ("end", 35), ("home", 36), ("left", 37), ("up", 38), ("right", 39), ("down", 40), ("delete", 46)] {
            assert_eq!(events(name), [(code, 1), (code, 3)], "{name}");
        }
        for (name, code) in [("enter", 13), ("a", 65)] {
            assert_eq!(events(name), [(code, 0), (code, 2)], "{name}");
        }
        for e in unicode_events("!%&'(") {
            assert!(e.vk == 0 && (e.flags == 4 || e.flags == 6));
        }
    }

    #[test]
    fn a_failed_key_still_releases_what_was_held() {
        let mut out = Vec::new();
        let mut n = 0;
        let r = press_chord("ctrl+shift+a", &mut |e| {
            n += 1;
            if n == 3 {
                anyhow::bail!("被拦截");
            }
            out.push((e.vk, e.flags));
            Ok(())
        });
        assert!(r.is_err());
        assert_eq!(out, [(17, 0), (16, 0), (16, 2), (17, 2)]);
    }

    #[test]
    fn unicode_typing_sends_each_utf16_unit() {
        let e = unicode_events("你🌐");
        assert_eq!(e.len(), 6);
        assert_eq!(e[0], KeyEvent { vk: 0, scan: 0x4f60, flags: 4 });
        assert_eq!(e[1].flags, 6);
    }
}
