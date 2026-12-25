//! 常用 evdev 键码常量与热键解析。
//!
//! 数值来自 Linux `include/uapi/linux/input-event-codes.h`。只收录热键与测试会用到的键，
//! 完整键码表由平台层（evdev crate）负责。

pub const KEY_ESC: u16 = 1;
pub const KEY_1: u16 = 2;
pub const KEY_0: u16 = 11;
pub const KEY_BACKSPACE: u16 = 14;
pub const KEY_TAB: u16 = 15;
pub const KEY_Q: u16 = 16;
pub const KEY_ENTER: u16 = 28;
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_A: u16 = 30;
pub const KEY_GRAVE: u16 = 41;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_Z: u16 = 44;
pub const KEY_RIGHTSHIFT: u16 = 54;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_SPACE: u16 = 57;
pub const KEY_F1: u16 = 59;
pub const KEY_F10: u16 = 68;
pub const KEY_SCROLLLOCK: u16 = 70;
pub const KEY_F11: u16 = 87;
pub const KEY_F12: u16 = 88;
pub const KEY_RIGHTCTRL: u16 = 97;
pub const KEY_RIGHTALT: u16 = 100;
pub const KEY_PAUSE: u16 = 119;
pub const KEY_LEFTMETA: u16 = 125;
pub const KEY_RIGHTMETA: u16 = 126;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;

/// 键盘字母行（QWERTY 物理位置）对应的键码，用于解析 `A`..`Z`。
const LETTERS: [(char, u16); 26] = [
    ('Q', 16),
    ('W', 17),
    ('E', 18),
    ('R', 19),
    ('T', 20),
    ('Y', 21),
    ('U', 22),
    ('I', 23),
    ('O', 24),
    ('P', 25),
    ('A', 30),
    ('S', 31),
    ('D', 32),
    ('F', 33),
    ('G', 34),
    ('H', 35),
    ('J', 36),
    ('K', 37),
    ('L', 38),
    ('Z', 44),
    ('X', 45),
    ('C', 46),
    ('V', 47),
    ('B', 48),
    ('N', 49),
    ('M', 50),
];

/// 把键名解析成 evdev 键码。大小写不敏感，可带或不带 `KEY_` 前缀。
pub fn parse_key(name: &str) -> Option<u16> {
    let upper = name.trim().to_ascii_uppercase();
    let n = upper.strip_prefix("KEY_").unwrap_or(&upper);
    let code = match n {
        "ESC" => KEY_ESC,
        "TAB" => KEY_TAB,
        "ENTER" => KEY_ENTER,
        "BACKSPACE" => KEY_BACKSPACE,
        "SPACE" => KEY_SPACE,
        "GRAVE" => KEY_GRAVE,
        "LEFTCTRL" | "CTRL" => KEY_LEFTCTRL,
        "RIGHTCTRL" => KEY_RIGHTCTRL,
        "LEFTSHIFT" | "SHIFT" => KEY_LEFTSHIFT,
        "RIGHTSHIFT" => KEY_RIGHTSHIFT,
        "LEFTALT" | "ALT" => KEY_LEFTALT,
        "RIGHTALT" => KEY_RIGHTALT,
        "LEFTMETA" | "META" | "SUPER" => KEY_LEFTMETA,
        "RIGHTMETA" => KEY_RIGHTMETA,
        "SCROLLLOCK" => KEY_SCROLLLOCK,
        "PAUSE" => KEY_PAUSE,
        _ => {
            let mut chars = n.chars();
            match (chars.next(), chars.next()) {
                (Some(c @ 'A'..='Z'), None) => {
                    return LETTERS.iter().find(|(l, _)| *l == c).map(|(_, k)| *k);
                }
                (Some('0'), None) => KEY_0,
                (Some(c @ '1'..='9'), None) => KEY_1 + (c as u16 - '1' as u16),
                (Some('F'), Some(_)) => {
                    let num: u16 = n[1..].parse().ok()?;
                    match num {
                        1..=10 => KEY_F1 + num - 1,
                        11 => KEY_F11,
                        12 => KEY_F12,
                        _ => return None,
                    }
                }
                _ => return None,
            }
        }
    };
    Some(code)
}

/// 组合热键，例如 `LEFTCTRL+LEFTALT+SPACE`：集合中所有键同时处于按下状态即触发。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hotkey {
    keys: Vec<u16>,
}

impl Hotkey {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut keys = Vec::new();
        for part in spec.split('+') {
            let code = parse_key(part).ok_or_else(|| format!("unknown key name: {part:?}"))?;
            if !keys.contains(&code) {
                keys.push(code);
            }
        }
        if keys.is_empty() {
            return Err("empty hotkey".into());
        }
        Ok(Self { keys })
    }

    pub fn keys(&self) -> &[u16] {
        &self.keys
    }

    pub fn contains(&self, code: u16) -> bool {
        self.keys.contains(&code)
    }

    /// 给定“当前按住的键”判断热键是否完整按下。
    pub fn is_satisfied(&self, held: impl Fn(u16) -> bool) -> bool {
        self.keys.iter().all(|k| held(*k))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_names() {
        assert_eq!(parse_key("a"), Some(KEY_A));
        assert_eq!(parse_key("KEY_Z"), Some(KEY_Z));
        assert_eq!(parse_key("q"), Some(KEY_Q));
        assert_eq!(parse_key("1"), Some(KEY_1));
        assert_eq!(parse_key("0"), Some(KEY_0));
        assert_eq!(parse_key("f1"), Some(KEY_F1));
        assert_eq!(parse_key("F10"), Some(KEY_F10));
        assert_eq!(parse_key("F12"), Some(KEY_F12));
        assert_eq!(parse_key("F13"), None);
        assert_eq!(parse_key("ctrl"), Some(KEY_LEFTCTRL));
        assert_eq!(parse_key("nope"), None);
    }

    #[test]
    fn hotkey() {
        let hk = Hotkey::parse("LEFTCTRL+LEFTALT+SPACE").unwrap();
        assert_eq!(hk.keys(), &[KEY_LEFTCTRL, KEY_LEFTALT, KEY_SPACE]);
        assert!(hk.is_satisfied(|k| [KEY_LEFTCTRL, KEY_LEFTALT, KEY_SPACE, KEY_A].contains(&k)));
        assert!(!hk.is_satisfied(|k| k == KEY_LEFTCTRL));
        assert!(Hotkey::parse("ctrl+bogus").is_err());
    }
}
