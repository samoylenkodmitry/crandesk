//! Low-latency Bluetooth HID Mouse + Keyboard + Consumer Control bridge for stock iOS.
//!
//! Apple iOS forbids apps from injecting touches or keys into other apps, but natively accepts
//! standard Bluetooth HID keyboards and mice (with AssistiveTouch pointer control) at sub-10 ms
//! latency across every app, lock screen, and system menu.
//!
//! This crate provides:
//! - Standard Bluetooth/USB Combo HID Report Descriptor (Report 1 = Keyboard, Report 2 = Mouse,
//!   Report 3 = Consumer Control)
//! - Deterministic `InputAction -> HID report` encoder (`HidTranslator`)
//! - Zero-hardcode LAN discovery + datagram transport (`CRHD` on UDP port `9971`) so iOS
//!   ReplayKit hosts (and macOS/Linux/CranOS viewers) automatically locate the paired BT HID
//!   bridge on the local network.

use crandesk_proto::message::{InputAction, Key, MouseButton, mods};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

pub const HID_BRIDGE_PORT: u16 = 9971;
pub const HID_MAGIC: [u8; 4] = *b"CRHD";
pub const KIND_HID_QUERY: u8 = 1;
pub const KIND_HID_ANSWER: u8 = 2;
pub const KIND_HID_INPUT: u8 = 3;

/// Standard USB/Bluetooth Combo HID Report Descriptor:
/// - Report ID 1: Boot-compatible 8-byte Keyboard (modifiers + reserved + 6 keycodes)
/// - Report ID 2: 5-byte Relative Mouse (buttons + X + Y + vertical wheel + horizontal pan)
/// - Report ID 3: 2-byte Consumer Control (AC Home, AC Back, Volume, Play/Pause)
pub const COMBO_HID_REPORT_DESCRIPTOR: &[u8] = &[
    // --- Report ID 1: Keyboard ---
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x06, // Usage (Keyboard)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x01, //   Report ID (1)
    0x05, 0x07, //   Usage Page (Keyboard/Keypad)
    0x19, 0xE0, //   Usage Minimum (Left Control)
    0x29, 0xE7, //   Usage Maximum (Right GUI)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x75, 0x01, //   Report Size (1)
    0x95, 0x08, //   Report Count (8)
    0x81, 0x02, //   Input (Data, Variable, Absolute)
    0x95, 0x01, //   Report Count (1)
    0x75, 0x08, //   Report Size (8)
    0x81, 0x01, //   Input (Constant)
    0x95, 0x06, //   Report Count (6)
    0x75, 0x08, //   Report Size (8)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x65, //   Logical Maximum (101)
    0x05, 0x07, //   Usage Page (Keyboard/Keypad)
    0x19, 0x00, //   Usage Minimum (0)
    0x29, 0x65, //   Usage Maximum (101)
    0x81, 0x00, //   Input (Data, Array)
    0xC0, // End Collection
    // --- Report ID 2: Relative Mouse + Vertical/Horizontal Scroll ---
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x02, //   Report ID (2)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Button)
    0x19, 0x01, //     Usage Minimum (Button 1)
    0x29, 0x05, //     Usage Maximum (Button 5)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x05, //     Report Count (5)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x95, 0x01, //     Report Count (1)
    0x75, 0x03, //     Report Size (3)
    0x81, 0x01, //     Input (Constant)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7F, //     Logical Maximum (127)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x03, //     Report Count (3)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0x05, 0x0C, //     Usage Page (Consumer)
    0x0A, 0x38, 0x02, // Usage (AC Pan)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0xC0, //   End Collection
    0xC0, // End Collection
    // --- Report ID 3: Consumer Control (Home / Back) ---
    0x05, 0x0C, // Usage Page (Consumer)
    0x09, 0x01, // Usage (Consumer Control)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x03, //   Report ID (3)
    0x19, 0x00, //   Usage Minimum (0)
    0x2A, 0xFF, 0x03, // Usage Maximum (0x03FF)
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xFF, 0x03, // Logical Maximum (0x03FF)
    0x75, 0x10, //   Report Size (16)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x00, //   Input (Data, Array)
    0xC0, // End Collection
];

/// One BT HID Interrupt report frame (`0xA1` DATA|INPUT header + Report ID + payload).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HidReport {
    Keyboard {
        modifiers: u8,
        keys: [u8; 6],
    },
    Mouse {
        buttons: u8,
        dx: i8,
        dy: i8,
        wheel_v: i8,
        wheel_h: i8,
    },
    Consumer {
        usage: u16,
    },
}

impl HidReport {
    /// Encodes as a Bluetooth HID Interrupt channel (`PSM 19`) frame starting with `0xA1`.
    pub fn to_bt_interrupt_frame(&self) -> Vec<u8> {
        match *self {
            HidReport::Keyboard { modifiers, keys } => {
                vec![
                    0xA1, 0x01, modifiers, 0x00, keys[0], keys[1], keys[2], keys[3], keys[4],
                    keys[5],
                ]
            }
            HidReport::Mouse {
                buttons,
                dx,
                dy,
                wheel_v,
                wheel_h,
            } => vec![
                0xA1,
                0x02,
                buttons,
                dx as u8,
                dy as u8,
                wheel_v as u8,
                wheel_h as u8,
            ],
            HidReport::Consumer { usage } => {
                let [lo, hi] = usage.to_le_bytes();
                vec![0xA1, 0x03, lo, hi]
            }
        }
    }
}

/// Stateful translator converting CranDesk `InputAction`s into USB/BT HID reports.
pub struct HidTranslator {
    screen_w: f32,
    screen_h: f32,
    last_norm: Option<(f32, f32)>,
    mouse_buttons: u8,
    kbd_mods: u8,
    pressed_keys: Vec<u8>,
}

impl Default for HidTranslator {
    fn default() -> Self {
        Self::new(390.0, 844.0)
    }
}

impl HidTranslator {
    pub fn new(screen_w: f32, screen_h: f32) -> Self {
        Self {
            screen_w: screen_w.max(100.0),
            screen_h: screen_h.max(100.0),
            last_norm: None,
            mouse_buttons: 0,
            kbd_mods: 0,
            pressed_keys: Vec::with_capacity(6),
        }
    }

    pub fn set_screen_points(&mut self, w: f32, h: f32) {
        self.screen_w = w.max(100.0);
        self.screen_h = h.max(100.0);
    }

    /// Translates one [`InputAction`] into zero or more [`HidReport`]s.
    pub fn translate(&mut self, action: &InputAction) -> Vec<HidReport> {
        let mut out = Vec::new();
        match action {
            InputAction::PointerMoveAbs { x, y } => {
                let nx = x.clamp(0.0, 1.0);
                let ny = y.clamp(0.0, 1.0);
                if let Some((px, py)) = self.last_norm {
                    let dx = ((nx - px) * self.screen_w).round() as i32;
                    let dy = ((ny - py) * self.screen_h).round() as i32;
                    self.emit_rel_move(dx, dy, &mut out);
                }
                self.last_norm = Some((nx, ny));
            }
            InputAction::PointerMoveRel { dx, dy } => {
                self.emit_rel_move(*dx, *dy, &mut out);
            }
            InputAction::PointerButton {
                button,
                pressed,
                x,
                y,
            } => {
                let nx = x.clamp(0.0, 1.0);
                let ny = y.clamp(0.0, 1.0);
                if let Some((px, py)) = self.last_norm {
                    let dx = ((nx - px) * self.screen_w).round() as i32;
                    let dy = ((ny - py) * self.screen_h).round() as i32;
                    self.emit_rel_move(dx, dy, &mut out);
                }
                self.last_norm = Some((nx, ny));
                match button {
                    MouseButton::Middle => {
                        if *pressed {
                            // Middle click triggers iOS Home (`AC Home` 0x0223).
                            out.push(HidReport::Consumer { usage: 0x0223 });
                            out.push(HidReport::Consumer { usage: 0x0000 });
                        }
                    }
                    _ => {
                        let bit = match button {
                            MouseButton::Left => 1 << 0,
                            MouseButton::Right => 1 << 1,
                            MouseButton::Back => 1 << 3,
                            MouseButton::Forward => 1 << 4,
                            MouseButton::Middle => 1 << 2,
                        };
                        if *pressed {
                            self.mouse_buttons |= bit;
                        } else {
                            self.mouse_buttons &= !bit;
                        }
                        out.push(HidReport::Mouse {
                            buttons: self.mouse_buttons,
                            dx: 0,
                            dy: 0,
                            wheel_v: 0,
                            wheel_h: 0,
                        });
                    }
                }
            }
            InputAction::PointerDragStart { button, x, y } => {
                let nx = x.clamp(0.0, 1.0);
                let ny = y.clamp(0.0, 1.0);
                if let Some((px, py)) = self.last_norm {
                    let dx = ((nx - px) * self.screen_w).round() as i32;
                    let dy = ((ny - py) * self.screen_h).round() as i32;
                    self.emit_rel_move(dx, dy, &mut out);
                }
                self.last_norm = Some((nx, ny));
                if *button == MouseButton::Left {
                    self.mouse_buttons |= 1;
                    out.push(HidReport::Mouse {
                        buttons: self.mouse_buttons,
                        dx: 0,
                        dy: 0,
                        wheel_v: 0,
                        wheel_h: 0,
                    });
                }
            }
            InputAction::Scroll { dx, dy } => {
                let wh = (dx / 24.0).round().clamp(-127.0, 127.0) as i8;
                let wv = (dy / 24.0).round().clamp(-127.0, 127.0) as i8;
                if wh != 0 || wv != 0 {
                    out.push(HidReport::Mouse {
                        buttons: self.mouse_buttons,
                        dx: 0,
                        dy: 0,
                        wheel_v: wv,
                        wheel_h: wh,
                    });
                }
            }
            InputAction::Key {
                key,
                pressed,
                modifiers,
            } => {
                self.kbd_mods = map_mods_to_hid(*modifiers);
                if let Some(mod_bit) = modifier_key_bit(*key) {
                    if *pressed {
                        self.kbd_mods |= mod_bit;
                    } else {
                        self.kbd_mods &= !mod_bit;
                    }
                    out.push(self.kbd_report());
                } else if let Some((usage, need_shift)) = map_key_to_hid(*key) {
                    if *pressed {
                        if need_shift {
                            self.kbd_mods |= 0x02;
                        }
                        if !self.pressed_keys.contains(&usage) && self.pressed_keys.len() < 6 {
                            self.pressed_keys.push(usage);
                        }
                    } else {
                        self.pressed_keys.retain(|&k| k != usage);
                    }
                    out.push(self.kbd_report());
                }
            }
            InputAction::Text { text } => {
                for ch in text.chars() {
                    if let Some((usage, shift)) = char_to_hid(ch) {
                        let m = if shift { 0x02 } else { 0x00 };
                        out.push(HidReport::Keyboard {
                            modifiers: m,
                            keys: [usage, 0, 0, 0, 0, 0],
                        });
                        out.push(HidReport::Keyboard {
                            modifiers: 0,
                            keys: [0; 6],
                        });
                    }
                }
            }
        }
        out
    }

    fn emit_rel_move(&self, mut dx: i32, mut dy: i32, out: &mut Vec<HidReport>) {
        while dx != 0 || dy != 0 {
            let sx = dx.clamp(-127, 127) as i8;
            let sy = dy.clamp(-127, 127) as i8;
            dx -= sx as i32;
            dy -= sy as i32;
            out.push(HidReport::Mouse {
                buttons: self.mouse_buttons,
                dx: sx,
                dy: sy,
                wheel_v: 0,
                wheel_h: 0,
            });
        }
    }

    fn kbd_report(&self) -> HidReport {
        let mut keys = [0u8; 6];
        for (i, &k) in self.pressed_keys.iter().take(6).enumerate() {
            keys[i] = k;
        }
        HidReport::Keyboard {
            modifiers: self.kbd_mods,
            keys,
        }
    }
}

fn map_mods_to_hid(m: u8) -> u8 {
    let mut out = 0u8;
    if m & mods::CTRL != 0 {
        out |= 0x01;
    }
    if m & mods::SHIFT != 0 {
        out |= 0x02;
    }
    if m & mods::ALT != 0 {
        out |= 0x04;
    }
    if m & mods::META != 0 {
        out |= 0x08;
    }
    out
}

fn modifier_key_bit(key: Key) -> Option<u8> {
    Some(match key {
        Key::ControlLeft => 0x01,
        Key::ShiftLeft => 0x02,
        Key::AltLeft => 0x04,
        Key::MetaLeft => 0x08,
        Key::ControlRight => 0x10,
        Key::ShiftRight => 0x20,
        Key::AltRight => 0x40,
        Key::MetaRight => 0x80,
        _ => return None,
    })
}

fn map_key_to_hid(key: Key) -> Option<(u8, bool)> {
    Some(match key {
        Key::Char(b) => return char_to_hid(b as char),
        Key::Enter => (0x28, false),
        Key::Escape => (0x29, false),
        Key::Backspace => (0x2A, false),
        Key::Tab => (0x2B, false),
        Key::Space => (0x2C, false),
        Key::CapsLock => (0x39, false),
        Key::F1 => (0x3A, false),
        Key::F2 => (0x3B, false),
        Key::F3 => (0x3C, false),
        Key::F4 => (0x3D, false),
        Key::F5 => (0x3E, false),
        Key::F6 => (0x3F, false),
        Key::F7 => (0x40, false),
        Key::F8 => (0x41, false),
        Key::F9 => (0x42, false),
        Key::F10 => (0x43, false),
        Key::F11 => (0x44, false),
        Key::F12 => (0x45, false),
        Key::Home => (0x4A, false),
        Key::PageUp => (0x4B, false),
        Key::Delete => (0x4C, false),
        Key::End => (0x4D, false),
        Key::PageDown => (0x4E, false),
        Key::Right => (0x4F, false),
        Key::Left => (0x50, false),
        Key::Down => (0x51, false),
        Key::Up => (0x52, false),
        _ => return None,
    })
}

fn char_to_hid(ch: char) -> Option<(u8, bool)> {
    Some(match ch {
        'a'..='z' => (0x04 + (ch as u8 - b'a'), false),
        'A'..='Z' => (0x04 + (ch as u8 - b'A'), true),
        '1'..='9' => (0x1E + (ch as u8 - b'1'), false),
        '0' => (0x27, false),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        '\n' | '\r' => (0x28, false),
        '\t' => (0x2B, false),
        ' ' => (0x2C, false),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        '=' => (0x2E, false),
        '+' => (0x2E, true),
        '[' => (0x2F, false),
        '{' => (0x2F, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        _ => return None,
    })
}

/// Encodes one `InputAction` into a compact `CRHD` LAN UDP datagram for `crandesk-bt-hid`.
pub fn encode_hid_input(action: &InputAction) -> Option<Vec<u8>> {
    let body = postcard::to_allocvec(action).ok()?;
    let mut out = Vec::with_capacity(5 + body.len());
    out.extend_from_slice(&HID_MAGIC);
    out.push(KIND_HID_INPUT);
    out.extend_from_slice(&body);
    Some(out)
}

/// Decodes one `CRHD` LAN UDP input datagram.
pub fn decode_hid_input(pkt: &[u8]) -> Option<InputAction> {
    if pkt.len() < 6 || pkt[0..4] != HID_MAGIC || pkt[4] != KIND_HID_INPUT {
        return None;
    }
    postcard::from_bytes(&pkt[5..]).ok()
}

/// Broadcasts a `CRHD` discovery probe on UDP port `9971` to locate an online `crandesk-bt-hid`
/// bridge on the local network with zero hardcoded IPs.
pub fn discover_hid_bridge(timeout: Duration) -> Option<SocketAddr> {
    let sock = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .ok()?;
    let _ = sock.set_broadcast(true);
    let _ = sock.set_nonblocking(true);
    let _ = sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into());
    let udp: UdpSocket = sock.into();
    let query = [
        HID_MAGIC[0],
        HID_MAGIC[1],
        HID_MAGIC[2],
        HID_MAGIC[3],
        KIND_HID_QUERY,
    ];
    let mut targets: Vec<SocketAddr> = vec![SocketAddr::V4(SocketAddrV4::new(
        Ipv4Addr::BROADCAST,
        HID_BRIDGE_PORT,
    ))];
    for cand in crandesk_proto::discovery::local_candidates(HID_BRIDGE_PORT) {
        if let std::net::IpAddr::V4(v4) = cand.ip
            && !v4.is_loopback()
            && !v4.is_unspecified()
        {
            let o = v4.octets();
            let bcast = SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::new(o[0], o[1], o[2], 255),
                HID_BRIDGE_PORT,
            ));
            if !targets.contains(&bcast) {
                targets.push(bcast);
            }
        }
    }
    for target in targets {
        let _ = udp.send_to(&query, target);
    }
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 128];
    while Instant::now() < deadline {
        match udp.recv_from(&mut buf) {
            Ok((n, src)) if n >= 5 && buf[0..4] == HID_MAGIC && buf[4] == KIND_HID_ANSWER => {
                return Some(SocketAddr::new(src.ip(), HID_BRIDGE_PORT));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => break,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_mouse_drag_scroll_and_shifted_text_into_bt_hid_reports() {
        let mut tr = HidTranslator::new(400.0, 800.0);
        // First abs move establishes reference without jump.
        assert!(tr.translate(&InputAction::PointerMoveAbs { x: 0.5, y: 0.5 }).is_empty());
        // Move right by 0.1 * 400 = +40, down by 0.1 * 800 = +80.
        let moves = tr.translate(&InputAction::PointerMoveAbs { x: 0.6, y: 0.6 });
        assert_eq!(
            moves,
            vec![HidReport::Mouse {
                buttons: 0,
                dx: 40,
                dy: 80,
                wheel_v: 0,
                wheel_h: 0
            }]
        );
        // Left click press -> button bit 0 set.
        let press = tr.translate(&InputAction::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 0.6,
            y: 0.6,
        });
        assert_eq!(press[0].to_bt_interrupt_frame(), vec![0xA1, 0x02, 1, 0, 0, 0, 0]);

        // Text "Hi!" -> Shift+H, release, i, release, Shift+1, release.
        let typed = tr.translate(&InputAction::Text { text: "Hi!".into() });
        assert_eq!(typed.len(), 6);
        assert_eq!(
            typed[0],
            HidReport::Keyboard {
                modifiers: 0x02,
                keys: [0x0B, 0, 0, 0, 0, 0]
            }
        );
        assert_eq!(
            typed[2],
            HidReport::Keyboard {
                modifiers: 0x00,
                keys: [0x0C, 0, 0, 0, 0, 0]
            }
        );

        // CRHD UDP roundtrip.
        let act = InputAction::Scroll { dx: 0.0, dy: -48.0 };
        let pkt = encode_hid_input(&act).unwrap();
        assert_eq!(decode_hid_input(&pkt), Some(act));
    }
}
