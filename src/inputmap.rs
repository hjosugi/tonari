//! Translate GDK input values into what mutter's remote desktop API takes.
//! Free of GTK types so it can be unit tested.

use std::collections::BTreeSet;

use crate::proto::Msg;

// linux/input-event-codes.h
pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;
pub const BTN_SIDE: u32 = 0x113;
pub const BTN_EXTRA: u32 = 0x114;

/// XKB keycodes are evdev codes shifted by 8.
pub const XKB_OFFSET: u32 = 8;

// org.gnome.Mutter.RemoteDesktop.Session.NotifyPointerAxis flags.
pub const AXIS_FINISH: u32 = 1;
pub const AXIS_SOURCE_WHEEL: u32 = 2;
pub const AXIS_SOURCE_FINGER: u32 = 4;
/// One wheel notch is 10.0 in NotifyPointerAxis units.
pub const WHEEL_STEP: f64 = 10.0;

pub const AXIS_VERTICAL: u32 = 0;
pub const AXIS_HORIZONTAL: u32 = 1;

pub fn evdev_button(gdk_button: u32) -> Option<u32> {
    match gdk_button {
        1 => Some(BTN_LEFT),
        2 => Some(BTN_MIDDLE),
        3 => Some(BTN_RIGHT),
        8 => Some(BTN_SIDE),
        9 => Some(BTN_EXTRA),
        _ => None,
    }
}

pub fn evdev_key(xkb_keycode: u32) -> Option<u32> {
    xkb_keycode.checked_sub(XKB_OFFSET).filter(|&c| c > 0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScrollKind {
    /// Smooth deltas measured in wheel notches.
    Wheel,
    /// Smooth deltas in surface pixels, from a touchpad.
    Surface,
    Up,
    Down,
    Left,
    Right,
}

pub fn scroll_message(kind: ScrollKind, dx: f64, dy: f64, stop: bool) -> Option<Msg> {
    match kind {
        ScrollKind::Up => Some(Msg::ScrollDiscrete {
            a: AXIS_VERTICAL,
            n: -1,
        }),
        ScrollKind::Down => Some(Msg::ScrollDiscrete {
            a: AXIS_VERTICAL,
            n: 1,
        }),
        ScrollKind::Left => Some(Msg::ScrollDiscrete {
            a: AXIS_HORIZONTAL,
            n: -1,
        }),
        ScrollKind::Right => Some(Msg::ScrollDiscrete {
            a: AXIS_HORIZONTAL,
            n: 1,
        }),
        ScrollKind::Wheel => (dx != 0.0 || dy != 0.0).then_some(Msg::Scroll {
            dx: dx * WHEEL_STEP,
            dy: dy * WHEEL_STEP,
            f: AXIS_SOURCE_WHEEL,
        }),
        ScrollKind::Surface => (dx != 0.0 || dy != 0.0 || stop).then_some(Msg::Scroll {
            dx,
            dy,
            f: AXIS_SOURCE_FINGER | if stop { AXIS_FINISH } else { 0 },
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hotkey {
    /// Hand the screen back to this PC (minimize the window).
    Local,
    /// Disconnect and remove the virtual monitor.
    Quit,
    Fullscreen,
    Stats,
    ViewOnly,
    Mirror,
    Settings,
}

// evdev codes of the hotkey letters. Physical keys, so the shortcuts sit in
// the same place whatever the keyboard layout.
pub const KEY_Q: u32 = 16;
pub const KEY_S: u32 = 31;
pub const KEY_D: u32 = 32;
pub const KEY_Z: u32 = 44;
pub const KEY_X: u32 = 45;
pub const KEY_M: u32 = 50;

/// Ctrl+Alt+Shift+<key>, the same family of shortcuts Moonlight uses.
pub fn hotkey(evdev_code: u32, ctrl: bool, alt: bool, shift: bool) -> Option<Hotkey> {
    if !(ctrl && alt && shift) {
        return None;
    }
    match evdev_code {
        KEY_D => Some(Hotkey::Local),
        KEY_Q => Some(Hotkey::Quit),
        KEY_Z => Some(Hotkey::ViewOnly),
        KEY_X => Some(Hotkey::Fullscreen),
        KEY_S => Some(Hotkey::Stats),
        KEY_M => Some(Hotkey::Mirror),
        51 => Some(Hotkey::Settings), // KEY_COMMA
        _ => None,
    }
}

/// What the remote side believes is held down.
///
/// Wayland clients repeat keys themselves, so a second press of a held key is
/// a local repeat and must not reach the server, which repeats on its own. A
/// release is only forwarded for something whose press was.
#[derive(Default, Debug, Clone)]
pub struct PressedSet {
    down: BTreeSet<u32>,
}

impl PressedSet {
    pub fn contains(&self, code: u32) -> bool {
        self.down.contains(&code)
    }

    pub fn update(&mut self, code: u32, pressed: bool) -> bool {
        if pressed {
            self.press(code)
        } else {
            self.release(code)
        }
    }

    pub fn press(&mut self, code: u32) -> bool {
        self.down.insert(code)
    }

    pub fn release(&mut self, code: u32) -> bool {
        self.down.remove(&code)
    }

    pub fn release_all(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.down).into_iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.down.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_and_keys() {
        assert_eq!(evdev_button(1), Some(BTN_LEFT));
        assert_eq!(evdev_button(3), Some(BTN_RIGHT));
        assert_eq!(evdev_button(2), Some(BTN_MIDDLE));
        assert_eq!(evdev_button(9), Some(BTN_EXTRA));
        assert_eq!(evdev_button(4), None);
        assert_eq!(evdev_key(38), Some(30)); // KEY_A
        assert_eq!(evdev_key(8), None);
        assert_eq!(evdev_key(3), None);
    }

    #[test]
    fn scrolling() {
        assert_eq!(
            scroll_message(ScrollKind::Up, 0.0, 0.0, false),
            Some(Msg::ScrollDiscrete { a: 0, n: -1 })
        );
        assert_eq!(
            scroll_message(ScrollKind::Right, 0.0, 0.0, false),
            Some(Msg::ScrollDiscrete { a: 1, n: 1 })
        );
        assert_eq!(
            scroll_message(ScrollKind::Wheel, 0.0, 1.0, false),
            Some(Msg::Scroll {
                dx: 0.0,
                dy: 10.0,
                f: AXIS_SOURCE_WHEEL
            })
        );
        assert_eq!(scroll_message(ScrollKind::Wheel, 0.0, 0.0, false), None);
        assert_eq!(
            scroll_message(ScrollKind::Surface, 0.0, 0.0, true),
            Some(Msg::Scroll {
                dx: 0.0,
                dy: 0.0,
                f: AXIS_SOURCE_FINGER | AXIS_FINISH
            })
        );
        assert_eq!(scroll_message(ScrollKind::Surface, 0.0, 0.0, false), None);
    }

    #[test]
    fn hotkeys() {
        assert_eq!(hotkey(51, true, true, true), Some(Hotkey::Settings));
        assert_eq!(hotkey(51, true, false, false), None);
        assert_eq!(hotkey(KEY_M, true, true, true), Some(Hotkey::Mirror));
        assert_eq!(hotkey(KEY_D, true, true, true), Some(Hotkey::Local));
        assert_eq!(hotkey(KEY_Q, true, true, true), Some(Hotkey::Quit));
        assert_eq!(hotkey(KEY_Z, true, true, true), Some(Hotkey::ViewOnly));
        assert_eq!(hotkey(KEY_Z, true, false, true), None);
        assert_eq!(hotkey(KEY_X, true, true, true), Some(Hotkey::Fullscreen));
        assert_eq!(hotkey(KEY_D, true, true, false), None);
        assert_eq!(hotkey(30, true, true, true), None);
    }

    #[test]
    fn pressed_set_filters_repeats() {
        let mut s = PressedSet::default();
        assert!(s.press(30));
        assert!(!s.press(30));
        assert!(s.release(30));
        assert!(!s.release(30));
        s.press(29);
        s.press(56);
        assert_eq!(s.release_all(), vec![29, 56]);
        assert!(s.is_empty());
    }
}
