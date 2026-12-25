//! Linux evdev 键码 ↔ Windows Set 1 硬件扫描码与鼠标按钮映射。

use kvm_event::keycode::{BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, KEY_PAUSE};

/// 单个 Set 1 扫描码及其扩展前缀标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WinScan {
    /// 单字节扫描码；`extended` 为真表示需要 `0xE0` 前缀（`KEYEVENTF_EXTENDEDKEY`）。
    Scan { code: u8, extended: bool },
    /// Pause/Break：硬件上是 `E1 1D 45` 三字节序列，无法塞进单个 `wScan`。
    Pause,
}

impl WinScan {
    pub const fn plain(code: u8) -> Self {
        Self::Scan { code, extended: false }
    }

    pub const fn ext(code: u8) -> Self {
        Self::Scan { code, extended: true }
    }

    /// 编码为捕获侧规范化 16 位 Set 1 扫描码：扩展键为 `0xE000 | code`。
    ///
    /// `Pause` 是 `E1 1D 45` 多字节序列，无法由单个 `wScan` 表达，返回 `None`。
    pub const fn encode(self) -> Option<u16> {
        match self {
            Self::Scan { code, extended: false } => Some(code as u16),
            Self::Scan { code, extended: true } => Some(0xE000 | code as u16),
            Self::Pause => None,
        }
    }
}

/// 鼠标按钮的 Windows 虚拟按键语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WinMouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl WinMouseButton {
    /// `XBUTTON1`/`XBUTTON2` 的 `mouseData` 编号；普通按键没有。
    pub const fn xbutton_id(self) -> Option<u32> {
        match self {
            Self::X1 => Some(1),
            Self::X2 => Some(2),
            _ => None,
        }
    }
}

/// 一段 Pause/Break 三字节序列中的单步扫描码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanStep {
    pub scan: u8,
    pub key_up: bool,
}

/// Windows `VK_PAUSE`：Pause 钩子扫描码与 NumLock 冲突，需要靠虚拟键区分。
pub const VK_PAUSE: u16 = 0x13;

/// 完整的标准 PC 键盘 Linux evdev 键码 → Windows Set 1 扫描码表。
/// 扩展键（`E0` 前缀）以 [`WinScan::ext`] 标记，Pause/Break 单独用 `E1 1D 45` 序列。
const KEY_SCAN_TABLE: &[(u16, WinScan)] = &[
    (1, WinScan::plain(0x01)),
    (2, WinScan::plain(0x02)),
    (3, WinScan::plain(0x03)),
    (4, WinScan::plain(0x04)),
    (5, WinScan::plain(0x05)),
    (6, WinScan::plain(0x06)),
    (7, WinScan::plain(0x07)),
    (8, WinScan::plain(0x08)),
    (9, WinScan::plain(0x09)),
    (10, WinScan::plain(0x0A)),
    (11, WinScan::plain(0x0B)),
    (12, WinScan::plain(0x0C)),
    (13, WinScan::plain(0x0D)),
    (14, WinScan::plain(0x0E)),
    (15, WinScan::plain(0x0F)),
    (16, WinScan::plain(0x10)),
    (17, WinScan::plain(0x11)),
    (18, WinScan::plain(0x12)),
    (19, WinScan::plain(0x13)),
    (20, WinScan::plain(0x14)),
    (21, WinScan::plain(0x15)),
    (22, WinScan::plain(0x16)),
    (23, WinScan::plain(0x17)),
    (24, WinScan::plain(0x18)),
    (25, WinScan::plain(0x19)),
    (26, WinScan::plain(0x1A)),
    (27, WinScan::plain(0x1B)),
    (28, WinScan::plain(0x1C)),
    (29, WinScan::plain(0x1D)),
    (30, WinScan::plain(0x1E)),
    (31, WinScan::plain(0x1F)),
    (32, WinScan::plain(0x20)),
    (33, WinScan::plain(0x21)),
    (34, WinScan::plain(0x22)),
    (35, WinScan::plain(0x23)),
    (36, WinScan::plain(0x24)),
    (37, WinScan::plain(0x25)),
    (38, WinScan::plain(0x26)),
    (39, WinScan::plain(0x27)),
    (40, WinScan::plain(0x28)),
    (41, WinScan::plain(0x29)),
    (42, WinScan::plain(0x2A)),
    (43, WinScan::plain(0x2B)),
    (44, WinScan::plain(0x2C)),
    (45, WinScan::plain(0x2D)),
    (46, WinScan::plain(0x2E)),
    (47, WinScan::plain(0x2F)),
    (48, WinScan::plain(0x30)),
    (49, WinScan::plain(0x31)),
    (50, WinScan::plain(0x32)),
    (51, WinScan::plain(0x33)),
    (52, WinScan::plain(0x34)),
    (53, WinScan::plain(0x35)),
    (54, WinScan::plain(0x36)),
    (55, WinScan::plain(0x37)),
    (56, WinScan::plain(0x38)),
    (57, WinScan::plain(0x39)),
    (58, WinScan::plain(0x3A)),
    (59, WinScan::plain(0x3B)),
    (60, WinScan::plain(0x3C)),
    (61, WinScan::plain(0x3D)),
    (62, WinScan::plain(0x3E)),
    (63, WinScan::plain(0x3F)),
    (64, WinScan::plain(0x40)),
    (65, WinScan::plain(0x41)),
    (66, WinScan::plain(0x42)),
    (67, WinScan::plain(0x43)),
    (68, WinScan::plain(0x44)),
    (69, WinScan::plain(0x45)),
    (70, WinScan::plain(0x46)),
    (71, WinScan::plain(0x47)),
    (72, WinScan::plain(0x48)),
    (73, WinScan::plain(0x49)),
    (74, WinScan::plain(0x4A)),
    (75, WinScan::plain(0x4B)),
    (76, WinScan::plain(0x4C)),
    (77, WinScan::plain(0x4D)),
    (78, WinScan::plain(0x4E)),
    (79, WinScan::plain(0x4F)),
    (80, WinScan::plain(0x50)),
    (81, WinScan::plain(0x51)),
    (82, WinScan::plain(0x52)),
    (83, WinScan::plain(0x53)),
    (86, WinScan::plain(0x56)),
    (87, WinScan::plain(0x57)),
    (88, WinScan::plain(0x58)),
    (96, WinScan::ext(0x1C)),
    (97, WinScan::ext(0x1D)),
    (98, WinScan::ext(0x35)),
    (99, WinScan::ext(0x37)),
    (100, WinScan::ext(0x38)),
    (102, WinScan::ext(0x47)),
    (103, WinScan::ext(0x48)),
    (104, WinScan::ext(0x49)),
    (105, WinScan::ext(0x4B)),
    (106, WinScan::ext(0x4D)),
    (107, WinScan::ext(0x4F)),
    (108, WinScan::ext(0x50)),
    (109, WinScan::ext(0x51)),
    (110, WinScan::ext(0x52)),
    (111, WinScan::ext(0x53)),
    (113, WinScan::ext(0x20)),
    (114, WinScan::ext(0x2E)),
    (115, WinScan::ext(0x30)),
    (116, WinScan::ext(0x5E)),
    (117, WinScan::plain(0x59)),
    (119, WinScan::Pause),
    (121, WinScan::plain(0x7E)),
    (125, WinScan::ext(0x5B)),
    (126, WinScan::ext(0x5C)),
    (127, WinScan::ext(0x5D)),
    (140, WinScan::ext(0x21)),
    (142, WinScan::ext(0x5F)),
    (158, WinScan::ext(0x6A)),
    (159, WinScan::ext(0x69)),
    (163, WinScan::ext(0x19)),
    (164, WinScan::ext(0x22)),
    (165, WinScan::ext(0x10)),
    (166, WinScan::ext(0x24)),
    (172, WinScan::ext(0x32)),
    (173, WinScan::ext(0x67)),
    (183, WinScan::plain(0x64)),
    (184, WinScan::plain(0x65)),
    (185, WinScan::plain(0x66)),
    (186, WinScan::plain(0x67)),
    (187, WinScan::plain(0x68)),
    (188, WinScan::plain(0x69)),
    (189, WinScan::plain(0x6A)),
    (190, WinScan::plain(0x6B)),
    (191, WinScan::plain(0x6C)),
    (192, WinScan::plain(0x6D)),
    (193, WinScan::plain(0x6E)),
    (194, WinScan::plain(0x6F)),
];

pub fn evdev_to_scan(code: u16) -> Option<WinScan> {
    KEY_SCAN_TABLE.iter().find(|(evdev, _)| *evdev == code).map(|(_, scan)| *scan)
}

pub fn set1_to_evdev(encoded: u16) -> Option<u16> {
    KEY_SCAN_TABLE.iter().find(|(_, scan)| scan.encode() == Some(encoded)).map(|(evdev, _)| *evdev)
}

/// 把低级键盘钩子的 `KBDLLHOOKSTRUCT` 字段换算回 Linux evdev 键码。
///
/// Pause 的扫描码与 NumLock 相同，需优先用 `vkCode == VK_PAUSE` 识别；
/// 其余扩展键按 `LLKHF_EXTENDED` 拼回 `0xE000 | scanCode`。
pub fn hook_to_evdev(scan_code: u32, extended: bool, vk_code: u16) -> Option<u16> {
    if vk_code == VK_PAUSE {
        return Some(KEY_PAUSE);
    }
    let low = (scan_code & 0xFF) as u16;
    let encoded = if extended { 0xE000 | low } else { low };
    set1_to_evdev(encoded)
}

pub fn evdev_to_button(button: u16) -> Option<WinMouseButton> {
    match button {
        BTN_LEFT => Some(WinMouseButton::Left),
        BTN_RIGHT => Some(WinMouseButton::Right),
        BTN_MIDDLE => Some(WinMouseButton::Middle),
        BTN_SIDE => Some(WinMouseButton::X1),
        BTN_EXTRA => Some(WinMouseButton::X2),
        _ => None,
    }
}

/// Pause/Break 的 `E1 1D 45`（按下）与 `E1 9D C5`（抬起）拆分序列。
pub fn pause_sequence(pressed: bool) -> [ScanStep; 3] {
    let first = ScanStep { scan: 0xE1, key_up: false };
    if pressed {
        [first, ScanStep { scan: 0x1D, key_up: false }, ScanStep { scan: 0x45, key_up: false }]
    } else {
        [first, ScanStep { scan: 0x1D, key_up: true }, ScanStep { scan: 0x45, key_up: true }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::keycode::{
        BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, KEY_A, KEY_BACKSPACE, KEY_ESC, KEY_F1, KEY_F12,
        KEY_LEFTALT, KEY_LEFTCTRL, KEY_PAUSE, KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_Z,
    };

    const KEY_SYSRQ: u16 = 99;
    const KEY_F13: u16 = 183;
    const KEY_F24: u16 = 194;

    #[test]
    fn maps_alphanumerics_and_modifiers() {
        assert_eq!(evdev_to_scan(KEY_ESC), Some(WinScan::plain(0x01)));
        assert_eq!(evdev_to_scan(KEY_A), Some(WinScan::plain(0x1E)));
        assert_eq!(evdev_to_scan(KEY_Z), Some(WinScan::plain(0x2C)));
        assert_eq!(evdev_to_scan(KEY_LEFTCTRL), Some(WinScan::plain(0x1D)));
        assert_eq!(evdev_to_scan(KEY_LEFTALT), Some(WinScan::plain(0x38)));
        assert_eq!(evdev_to_scan(KEY_RIGHTALT), Some(WinScan::ext(0x38)));
        assert_eq!(evdev_to_scan(KEY_RIGHTCTRL), Some(WinScan::ext(0x1D)));
        assert_eq!(evdev_to_scan(KEY_SYSRQ), Some(WinScan::ext(0x37)));
    }

    #[test]
    fn maps_function_keys_and_extended_navigation() {
        assert_eq!(evdev_to_scan(KEY_F1), Some(WinScan::plain(0x3B)));
        assert_eq!(evdev_to_scan(KEY_F12), Some(WinScan::plain(0x58)));
        assert_eq!(evdev_to_scan(KEY_F13), Some(WinScan::plain(0x64)));
        assert_eq!(evdev_to_scan(KEY_F24), Some(WinScan::plain(0x6F)));
        assert_eq!(evdev_to_scan(103), Some(WinScan::ext(0x48)));
        assert_eq!(evdev_to_scan(105), Some(WinScan::ext(0x4B)));
        assert_eq!(evdev_to_scan(106), Some(WinScan::ext(0x4D)));
        assert_eq!(evdev_to_scan(108), Some(WinScan::ext(0x50)));
        assert_eq!(evdev_to_scan(110), Some(WinScan::ext(0x52)));
        assert_eq!(evdev_to_scan(111), Some(WinScan::ext(0x53)));
        assert_eq!(evdev_to_scan(86), Some(WinScan::plain(0x56)));
        assert_eq!(evdev_to_scan(125), Some(WinScan::ext(0x5B)));
        assert_eq!(evdev_to_scan(126), Some(WinScan::ext(0x5C)));
    }

    #[test]
    fn separates_e0_extended_and_e1_pause_sequences() {
        let up = evdev_to_scan(103).unwrap();
        assert_eq!(up.encode(), Some(0xE048));
        assert_eq!(evdev_to_scan(KEY_PAUSE), Some(WinScan::Pause));
        assert_eq!(WinScan::Pause.encode(), None);

        let make = pause_sequence(true);
        assert_eq!(make[0], ScanStep { scan: 0xE1, key_up: false });
        assert_eq!(make[1], ScanStep { scan: 0x1D, key_up: false });
        assert_eq!(make[2], ScanStep { scan: 0x45, key_up: false });

        let brk = pause_sequence(false);
        assert_eq!(brk[0], ScanStep { scan: 0xE1, key_up: false });
        assert_eq!(brk[1], ScanStep { scan: 0x1D, key_up: true });
        assert_eq!(brk[2], ScanStep { scan: 0x45, key_up: true });
    }

    #[test]
    fn decodes_hook_fields_including_pause_and_unknown_codes() {
        assert_eq!(hook_to_evdev(0x1E, false, 0x41), Some(KEY_A));
        assert_eq!(hook_to_evdev(0x48, true, 0x26), Some(103));
        assert_eq!(hook_to_evdev(0x45, false, 0x13), Some(KEY_PAUSE));
        assert_eq!(hook_to_evdev(0xFF, false, 0), None);
        assert_eq!(evdev_to_scan(0xFFFF), None);
    }

    #[test]
    fn set1_table_round_trips_in_both_directions() {
        for code in [KEY_ESC, KEY_A, KEY_Z, KEY_LEFTCTRL, KEY_RIGHTCTRL, KEY_BACKSPACE, KEY_F1, KEY_F24] {
            let scan = evdev_to_scan(code).unwrap();
            if let Some(encoded) = scan.encode() {
                assert_eq!(set1_to_evdev(encoded), Some(code));
            }
        }
        assert_eq!(set1_to_evdev(0xE048), Some(103));
        assert_eq!(set1_to_evdev(0x0056), Some(86));
        assert_eq!(set1_to_evdev(0xFFFF), None);
    }

    #[test]
    fn maps_mouse_buttons() {
        assert_eq!(evdev_to_button(BTN_LEFT), Some(WinMouseButton::Left));
        assert_eq!(evdev_to_button(BTN_RIGHT), Some(WinMouseButton::Right));
        assert_eq!(evdev_to_button(BTN_MIDDLE), Some(WinMouseButton::Middle));
        assert_eq!(evdev_to_button(BTN_SIDE), Some(WinMouseButton::X1));
        assert_eq!(evdev_to_button(BTN_EXTRA), Some(WinMouseButton::X2));
        assert_eq!(WinMouseButton::X1.xbutton_id(), Some(1));
        assert_eq!(WinMouseButton::X2.xbutton_id(), Some(2));
        assert_eq!(WinMouseButton::Left.xbutton_id(), None);
        assert_eq!(evdev_to_button(0x1FF), None);
    }
}
