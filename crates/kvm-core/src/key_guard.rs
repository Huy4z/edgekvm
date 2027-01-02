//! 按来源设备与键/鼠通道隔离的防卡键守卫，以及本机物理按键跟踪器。
//!
//! 任何单台远端设备断线、心跳超时、发送队列背压或被抢占时，只精确释放该来源在
//! 对应通道上遗留的按键/鼠标按钮，绝不误伤本机或其他独立连接。

use std::collections::{BTreeMap, BTreeSet};

use kvm_event::keycode::{KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL};
use kvm_event::{InputEvent, PressKind};
use kvm_proto::{ControlChannel, DeviceId};

/// 不可关闭的逃生热键：`LeftCtrl + LeftAlt + Backspace`。
pub const ESCAPE_HOTKEY_KEYS: [u16; 3] = [KEY_LEFTCTRL, KEY_LEFTALT, KEY_BACKSPACE];

/// 根据按下/抬起类型归属到对应的独立控制通道。
pub const fn channel_for_press_kind(kind: PressKind) -> ControlChannel {
    match kind {
        PressKind::Key => ControlChannel::Keyboard,
        PressKind::Button => ControlChannel::Pointer,
    }
}

/// 根据输入事件归属到对应的独立控制通道。
pub const fn channel_for_event(ev: &InputEvent) -> ControlChannel {
    match ev {
        InputEvent::Key { .. } => ControlChannel::Keyboard,
        InputEvent::MouseMotion { .. } | InputEvent::MouseButton { .. } | InputEvent::MouseScroll { .. } => {
            ControlChannel::Pointer
        }
    }
}

const fn channel_key(channel: ControlChannel) -> u8 {
    channel.to_wire()
}

fn channel_from_key(raw: u8) -> ControlChannel {
    match raw {
        0 => ControlChannel::Pointer,
        _ => ControlChannel::Keyboard,
    }
}

fn release_event(kind: PressKind, code: u16) -> InputEvent {
    match kind {
        PressKind::Key => InputEvent::Key { code, pressed: false },
        PressKind::Button => InputEvent::MouseButton { button: code, pressed: false },
    }
}

type ChannelSlot = ([u8; 32], u8);
type PressedSet = BTreeSet<(PressKind, u16)>;

/// 按 `(DeviceId, ControlChannel)` 严格隔离的防卡键守卫。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KeyGuard {
    pressed: BTreeMap<ChannelSlot, PressedSet>,
}

impl KeyGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// 跟踪某个来源设备在指定通道上的事件。
    ///
    /// 返回 `false` 表示这是一个“未记录过按下”的孤立抬起事件，调用方应丢弃。
    pub fn track(&mut self, source: DeviceId, channel: ControlChannel, ev: &InputEvent) -> bool {
        match ev.press_state() {
            Some((kind, code, true)) => {
                self.pressed.entry((source.0, channel_key(channel))).or_default().insert((kind, code));
                true
            }
            Some((kind, code, false)) => {
                let key = (source.0, channel_key(channel));
                let removed = self.pressed.get_mut(&key).is_some_and(|set| set.remove(&(kind, code)));
                if self.pressed.get(&key).is_some_and(BTreeSet::is_empty) {
                    self.pressed.remove(&key);
                }
                removed
            }
            None => true,
        }
    }

    /// 按事件的自然通道（键盘键走 `Keyboard`，鼠标按钮走 `Pointer`）自动跟踪。
    pub fn track_event(&mut self, source: DeviceId, ev: &InputEvent) -> bool {
        self.track(source, channel_for_event(ev), ev)
    }

    /// 精确释放指定来源在指定通道上所有仍处于按下的键/按钮。
    pub fn release_channel(&mut self, source: DeviceId, channel: ControlChannel) -> Vec<InputEvent> {
        let Some(set) = self.pressed.remove(&(source.0, channel_key(channel))) else {
            return Vec::new();
        };
        set.into_iter().map(|(kind, code)| release_event(kind, code)).collect()
    }

    /// 精确释放指定来源在所有通道上仍处于按下的键/按钮。
    pub fn release_source(&mut self, source: DeviceId) -> Vec<(ControlChannel, InputEvent)> {
        let mut out = Vec::new();
        for ch in [ControlChannel::Pointer, ControlChannel::Keyboard] {
            for ev in self.release_channel(source, ch) {
                out.push((ch, ev));
            }
        }
        out
    }

    /// 释放全部来源的全部已按下键/按钮（逃生热键或暂停本机共享时使用）。
    pub fn release_all(&mut self) -> Vec<(DeviceId, ControlChannel, InputEvent)> {
        let mut out = Vec::new();
        for ((dev_bytes, ch_raw), set) in std::mem::take(&mut self.pressed) {
            let dev = DeviceId(dev_bytes);
            let ch = channel_from_key(ch_raw);
            for (kind, code) in set {
                out.push((dev, ch, release_event(kind, code)));
            }
        }
        out
    }

    pub fn has_pressed(&self, source: DeviceId, channel: ControlChannel) -> bool {
        self.pressed.get(&(source.0, channel_key(channel))).is_some_and(|set| !set.is_empty())
    }

    pub fn has_any_for_source(&self, source: DeviceId) -> bool {
        self.has_pressed(source, ControlChannel::Pointer) || self.has_pressed(source, ControlChannel::Keyboard)
    }

    pub fn channel_len(&self, source: DeviceId, channel: ControlChannel) -> usize {
        self.pressed.get(&(source.0, channel_key(channel))).map_or(0, BTreeSet::len)
    }

    pub fn len(&self) -> usize {
        self.pressed.values().map(BTreeSet::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.pressed.is_empty()
    }
}

/// 本机物理按住的键盘键与鼠标按钮状态（两通道正交分离）。
///
/// - 鼠标跨共享边只检查 `has_held_buttons()`，绝不被打字中的键盘键阻塞；
/// - 键盘焦点切换只检查 `has_held_keys()`，绝不被鼠标点击按住的按钮阻塞；
/// - 不可关闭的逃生热键 `LeftCtrl + LeftAlt + Backspace` 在此处实时检测。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LocalHeldState {
    held_keys: BTreeSet<u16>,
    held_buttons: BTreeSet<u16>,
}

impl LocalHeldState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 观察一条本机物理输入事件；返回 `true` 表示刚刚触发不可关闭的逃生热键。
    pub fn observe(&mut self, ev: &InputEvent) -> bool {
        match ev.press_state() {
            Some((PressKind::Key, code, true)) => {
                let newly = self.held_keys.insert(code);
                newly
                    && ESCAPE_HOTKEY_KEYS.contains(&code)
                    && ESCAPE_HOTKEY_KEYS.iter().all(|k| self.held_keys.contains(k))
            }
            Some((PressKind::Key, code, false)) => {
                self.held_keys.remove(&code);
                false
            }
            Some((PressKind::Button, code, true)) => {
                self.held_buttons.insert(code);
                false
            }
            Some((PressKind::Button, code, false)) => {
                self.held_buttons.remove(&code);
                false
            }
            None => false,
        }
    }

    pub fn has_held_keys(&self) -> bool {
        !self.held_keys.is_empty()
    }

    pub fn has_held_buttons(&self) -> bool {
        !self.held_buttons.is_empty()
    }

    pub fn held_keys(&self) -> &BTreeSet<u16> {
        &self.held_keys
    }

    pub fn held_buttons(&self) -> &BTreeSet<u16> {
        &self.held_buttons
    }

    pub fn clear(&mut self) {
        self.held_keys.clear();
        self.held_buttons.clear();
    }
}
