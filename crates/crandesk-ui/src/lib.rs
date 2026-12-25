//! Shared Cranpose UI for CranDesk across macOS, Linux, CranOS, iOS, and Android.
//!
//! Uses a thin [`DeskUiHost`] adapter so the exact same composables run inside CranOS's
//! bare-metal kernel, macOS/Linux desktop windows, iOS, and Android.

use cranpose::prelude::*;
use cranpose::text::{FontWeight, TextUnit};
use cranpose_core::{LaunchedEffect, delay, remember, rememberMutableStateOf};
use cranpose_ui::{
    Alignment, BitmapPainter, BoxSpec, BoxWithConstraints, Color, ColumnSpec, ContentScale,
    HorizontalAlignment, ImageBitmap, Key as UiKey, KeyEvent, KeyEventType, LinearArrangement,
    Modifier, PointerButton, PointerEventKind, RowSpec, Size, TextFieldState, VerticalAlignment,
};
use crandesk_core::LatencySnapshot;
use crandesk_proto::message::{CodecMode, InputAction, Key as DeskKey, MouseButton, PathKind, mods};
use std::rc::Rc;
use std::time::Duration;

/// One discovered or saved peer rendered in the CranDesk lobby.
#[derive(Clone, Debug, PartialEq)]
pub struct PeerCard {
    pub name: String,
    pub endpoint: String,
    pub path_kind: Option<PathKind>,
    pub rtt_ms: Option<f32>,
    pub trusted: bool,
    pub online: bool,
}

/// Pending first-time connection awaiting approval on this host.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingApprovalUi {
    pub id: String,
    pub name: String,
    pub peer_addr: String,
    pub code_display: String,
}

/// Previously approved peer with live one-way remote control toggle.
#[derive(Clone, Debug, PartialEq)]
pub struct TrustedPeerUi {
    pub name: String,
    pub pubkey_hex: String,
    pub last_addr: String,
    pub allow_control: bool,
}

/// Snapshot of the live viewer/lobby state pulled into Cranpose composition.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeskUiState {
    pub self_name: String,
    pub host_running: bool,
    pub host_port: u16,
    pub peers: Vec<PeerCard>,
    pub pending_approvals: Vec<PendingApprovalUi>,
    pub trusted_peers: Vec<TrustedPeerUi>,
    pub connected_name: Option<String>,
    pub active_path: Option<PathKind>,
    pub active_addr: String,
    pub active_codec: CodecMode,
    pub frame_size: (u32, u32),
    pub stats: LatencySnapshot,
    pub status_line: String,
    pub show_hud: bool,
    pub safe_top_dp: f32,
    pub using_hw_video: bool,
}

/// Platform adapter backing [`CranDeskApp`].
pub trait DeskUiHost {
    fn state(&self) -> DeskUiState;
    fn current_frame(&self) -> Option<ImageBitmap>;
    fn cursor_overlay(&self) -> Option<(f32, f32, Option<ImageBitmap>)>;
    /// Returns active low-latency decoded hardware video frames when in H.264/HEVC mode.
    fn video_frames(&self) -> Option<cranpose::DecodedFrames> {
        None
    }
    fn on_refresh_peers(&self);
    fn on_connect(&self, endpoint: String);
    fn on_disconnect(&self);
    fn on_toggle_host(&self);
    fn on_set_codec(&self, codec: CodecMode);
    fn on_request_keyframe(&self);
    fn on_input(&self, action: InputAction);
    fn on_approve_peer(&self, _id: String, _allow_control: bool) {}
    fn on_deny_peer(&self, _id: String) {}
    fn on_set_peer_control(&self, _pubkey_hex: String, _allow_control: bool) {}
    fn on_revoke_peer(&self, _pubkey_hex: String) {}
}

/// `PartialEq`-compatible handle wrapping a [`DeskUiHost`] for Cranpose `#[composable]` args.
#[derive(Clone)]
pub struct DeskHostHandle(pub Rc<dyn DeskUiHost>);

impl PartialEq for DeskHostHandle {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

fn text_style(size: f32, color: Color, bold: bool) -> TextStyle {
    TextStyle {
        span_style: SpanStyle {
            color: Some(color),
            font_size: TextUnit::Sp(size),
            font_weight: bold.then_some(FontWeight::BOLD),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Computes `(ox, oy, rw, rh)` for a `ContentScale::Fit` remote frame inside `(vw, vh)`.
fn fit_rect(vw: f32, vh: f32, fw: f32, fh: f32) -> (f32, f32, f32, f32) {
    let vw = vw.max(1.0);
    let vh = vh.max(1.0);
    let fw = fw.max(1.0);
    let fh = fh.max(1.0);
    let scale = (vw / fw).min(vh / fh);
    let rw = fw * scale;
    let rh = fh * scale;
    ((vw - rw) * 0.5, (vh - rh) * 0.5, rw, rh)
}

fn map_pointer(px: f32, py: f32, vw: f32, vh: f32, fw: f32, fh: f32) -> (f32, f32) {
    let (ox, oy, rw, rh) = fit_rect(vw, vh, fw, fh);
    (((px - ox) / rw).clamp(0.0, 1.0), ((py - oy) / rh).clamp(0.0, 1.0))
}

fn map_mouse_button(btn: PointerButton) -> MouseButton {
    match btn {
        PointerButton::Primary => MouseButton::Left,
        PointerButton::Secondary => MouseButton::Right,
        PointerButton::Middle => MouseButton::Middle,
        PointerButton::Back => MouseButton::Back,
        PointerButton::Forward => MouseButton::Forward,
    }
}

fn map_key(event: &KeyEvent) -> Option<(DeskKey, u8)> {
    let mut m = 0u8;
    if event.is_shift_pressed() {
        m |= mods::SHIFT;
    }
    if event.is_ctrl_pressed() {
        m |= mods::CTRL;
    }
    if event.is_alt_pressed() {
        m |= mods::ALT;
    }
    if event.is_meta_pressed() {
        m |= mods::META;
    }
    let k = match event.key() {
        UiKey::A => DeskKey::Char(b'a'),
        UiKey::B => DeskKey::Char(b'b'),
        UiKey::C => DeskKey::Char(b'c'),
        UiKey::D => DeskKey::Char(b'd'),
        UiKey::E => DeskKey::Char(b'e'),
        UiKey::F => DeskKey::Char(b'f'),
        UiKey::G => DeskKey::Char(b'g'),
        UiKey::H => DeskKey::Char(b'h'),
        UiKey::I => DeskKey::Char(b'i'),
        UiKey::J => DeskKey::Char(b'j'),
        UiKey::K => DeskKey::Char(b'k'),
        UiKey::L => DeskKey::Char(b'l'),
        UiKey::M => DeskKey::Char(b'm'),
        UiKey::N => DeskKey::Char(b'n'),
        UiKey::O => DeskKey::Char(b'o'),
        UiKey::P => DeskKey::Char(b'p'),
        UiKey::Q => DeskKey::Char(b'q'),
        UiKey::R => DeskKey::Char(b'r'),
        UiKey::S => DeskKey::Char(b's'),
        UiKey::T => DeskKey::Char(b't'),
        UiKey::U => DeskKey::Char(b'u'),
        UiKey::V => DeskKey::Char(b'v'),
        UiKey::W => DeskKey::Char(b'w'),
        UiKey::X => DeskKey::Char(b'x'),
        UiKey::Y => DeskKey::Char(b'y'),
        UiKey::Z => DeskKey::Char(b'z'),
        UiKey::Zero => DeskKey::Char(b'0'),
        UiKey::One => DeskKey::Char(b'1'),
        UiKey::Two => DeskKey::Char(b'2'),
        UiKey::Three => DeskKey::Char(b'3'),
        UiKey::Four => DeskKey::Char(b'4'),
        UiKey::Five => DeskKey::Char(b'5'),
        UiKey::Six => DeskKey::Char(b'6'),
        UiKey::Seven => DeskKey::Char(b'7'),
        UiKey::Eight => DeskKey::Char(b'8'),
        UiKey::Nine => DeskKey::Char(b'9'),
        UiKey::Minus => DeskKey::Char(b'-'),
        UiKey::Equals => DeskKey::Char(b'='),
        UiKey::LeftBracket => DeskKey::Char(b'['),
        UiKey::RightBracket => DeskKey::Char(b']'),
        UiKey::Backslash => DeskKey::Char(b'\\'),
        UiKey::Semicolon => DeskKey::Char(b';'),
        UiKey::Apostrophe => DeskKey::Char(b'\''),
        UiKey::Comma => DeskKey::Char(b','),
        UiKey::Period => DeskKey::Char(b'.'),
        UiKey::Slash => DeskKey::Char(b'/'),
        UiKey::Grave => DeskKey::Char(b'`'),
        UiKey::Enter | UiKey::NumPadEnter => DeskKey::Enter,
        UiKey::Escape => DeskKey::Escape,
        UiKey::Backspace => DeskKey::Backspace,
        UiKey::Tab => DeskKey::Tab,
        UiKey::Spacebar => DeskKey::Space,
        UiKey::Delete => DeskKey::Delete,
        UiKey::MoveHome => DeskKey::Home,
        UiKey::MoveEnd => DeskKey::End,
        UiKey::PageUp => DeskKey::PageUp,
        UiKey::PageDown => DeskKey::PageDown,
        UiKey::DirectionLeft => DeskKey::Left,
        UiKey::DirectionRight => DeskKey::Right,
        UiKey::DirectionUp => DeskKey::Up,
        UiKey::DirectionDown => DeskKey::Down,
        UiKey::ShiftLeft => DeskKey::ShiftLeft,
        UiKey::ShiftRight => DeskKey::ShiftRight,
        UiKey::CtrlLeft => DeskKey::ControlLeft,
        UiKey::CtrlRight => DeskKey::ControlRight,
        UiKey::AltLeft => DeskKey::AltLeft,
        UiKey::AltRight => DeskKey::AltRight,
        UiKey::MetaLeft => DeskKey::MetaLeft,
        UiKey::MetaRight => DeskKey::MetaRight,
        UiKey::F1 => DeskKey::F1,
        UiKey::F2 => DeskKey::F2,
        UiKey::F3 => DeskKey::F3,
        UiKey::F4 => DeskKey::F4,
        UiKey::F5 => DeskKey::F5,
        UiKey::F6 => DeskKey::F6,
        UiKey::F7 => DeskKey::F7,
        UiKey::F8 => DeskKey::F8,
        UiKey::F9 => DeskKey::F9,
        UiKey::F10 => DeskKey::F10,
        UiKey::F11 => DeskKey::F11,
        UiKey::F12 => DeskKey::F12,
        _ => return None,
    };
    Some((k, m))
}

#[composable]
pub fn CranDeskApp(host: DeskHostHandle) {
    let tick = rememberMutableStateOf(|| 0u64);
    let hud_visible = rememberMutableStateOf(|| true);
    let state = host.0.state();
    let active = state.connected_name.is_some();

    let tick_set = tick.clone();
    LaunchedEffect(active, move |_| async move {
        let interval = if active {
            Duration::from_millis(4)
        } else {
            Duration::from_millis(250)
        };
        loop {
            delay(interval).await;
            tick_set.set(tick_set.get().wrapping_add(1));
        }
    });
    let _ = tick.get();

    let manual_addr = remember(|| TextFieldState::new("")).with(Clone::clone);
    let bg = Color::rgba(0.055, 0.065, 0.085, 1.0);

    Box(
        Modifier::empty().fill_max_size().background(bg),
        BoxSpec::new().content_alignment(Alignment::TOP_START),
        move || {
            if state.connected_name.is_some() {
                ViewerScreen(host.clone(), state.clone(), hud_visible.clone());
            } else {
                LobbyScreen(host.clone(), state.clone(), manual_addr.clone());
            }
        },
    );
}

#[composable]
fn LobbyScreen(host: DeskHostHandle, state: DeskUiState, manual_addr: TextFieldState) {
    let card_bg = Color::rgba(0.105, 0.12, 0.155, 1.0);
    let accent = Color::rgba(0.24, 0.62, 1.0, 1.0);
    let green = Color::rgba(0.20, 0.80, 0.46, 1.0);
    let cyan = Color::rgba(0.28, 0.78, 0.96, 1.0);
    let amber = Color::rgba(0.95, 0.72, 0.22, 1.0);
    let muted = Color::rgba(0.62, 0.67, 0.75, 1.0);
    let button_bg = Color::rgba(0.19, 0.22, 0.28, 1.0);
    let top_pad = 20.0 + state.safe_top_dp;

    Column(
        Modifier::empty()
            .fill_max_size()
            .padding_symmetric(20.0, top_pad),
        ColumnSpec::new()
            .vertical_arrangement(LinearArrangement::spaced_by(14.0))
            .horizontal_alignment(HorizontalAlignment::Start),
        move || {
            // Header
            Row(
                Modifier::empty().fill_max_width(),
                RowSpec::new()
                    .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                    .vertical_alignment(VerticalAlignment::CenterVertically),
                {
                    let host = host.clone();
                    let name = state.self_name.clone();
                    let running = state.host_running;
                    let port = state.host_port;
                    move || {
                        Column(
                            Modifier::empty().weight(1.0),
                            ColumnSpec::new()
                                .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                                .horizontal_alignment(HorizontalAlignment::Start),
                            {
                                let name = name.clone();
                                move || {
                                    Text(
                                        "CranDesk",
                                        Modifier::empty(),
                                        text_style(22.0, Color::WHITE, true),
                                    );
                                    Text(
                                        format!("{name}  •  :{port}"),
                                        Modifier::empty(),
                                        text_style(12.0, muted, false),
                                    );
                                }
                            },
                        );
                        Row(
                            Modifier::empty(),
                            RowSpec::new()
                                .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                                .vertical_alignment(VerticalAlignment::CenterVertically),
                            {
                                let host = host.clone();
                                move || {
                                    let label = if running { "Sharing" } else { "Share" };
                                    let pill_col = if running { green } else { button_bg };
                                    Box(
                                        Modifier::empty()
                                            .background(pill_col)
                                            .rounded_corners(8.0)
                                            .padding_symmetric(12.0, 8.0)
                                            .clickable({
                                                let h = host.clone();
                                                move |_pt| h.0.on_toggle_host()
                                            }),
                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                        move || {
                                            Text(
                                                label,
                                                Modifier::empty(),
                                                text_style(12.0, Color::WHITE, true),
                                            );
                                        },
                                    );
                                    Box(
                                        Modifier::empty()
                                            .background(button_bg)
                                            .rounded_corners(8.0)
                                            .padding_symmetric(12.0, 8.0)
                                            .clickable({
                                                let h = host.clone();
                                                move |_pt| h.0.on_refresh_peers()
                                            }),
                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                        || {
                                            Text(
                                                "Scan",
                                                Modifier::empty(),
                                                text_style(12.0, Color::WHITE, false),
                                            );
                                        },
                                    );
                                }
                            },
                        );
                    }
                },
            );

            // Direct connect row (LAN IP, Tailscale IP, or hostname:port)
            Row(
                Modifier::empty()
                    .fill_max_width()
                    .background(card_bg)
                    .rounded_corners(10.0)
                    .padding(10.0),
                RowSpec::new()
                    .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                    .vertical_alignment(VerticalAlignment::CenterVertically),
                {
                    let host = host.clone();
                    let addr_state = manual_addr.clone();
                    move || {
                        BasicTextField(
                            addr_state.clone(),
                            Modifier::empty()
                                .weight(1.0)
                                .background(Color::rgba(0.065, 0.075, 0.105, 1.0))
                                .rounded_corners(6.0)
                                .padding_symmetric(10.0, 8.0),
                            text_style(13.0, Color::WHITE, false),
                        );
                        Box(
                            Modifier::empty()
                                .background(accent)
                                .rounded_corners(8.0)
                                .padding_symmetric(16.0, 8.0)
                                .clickable({
                                    let h = host.clone();
                                    let st = addr_state.clone();
                                    move |_pt| {
                                        let ep = st.text().trim().to_owned();
                                        if !ep.is_empty() {
                                            h.0.on_connect(ep);
                                        }
                                    }
                                }),
                            BoxSpec::new().content_alignment(Alignment::CENTER),
                            || {
                                Text(
                                    "Connect",
                                    Modifier::empty(),
                                    text_style(13.0, Color::WHITE, true),
                                );
                            },
                        );
                    }
                },
            );

            if !state.pending_approvals.is_empty() {
                for req in state.pending_approvals.iter().cloned() {
                    let h = host.clone();
                    ApprovalBanner(h, req);
                }
            }

            if !state.status_line.is_empty() {
                Text(
                    state.status_line.clone(),
                    Modifier::empty(),
                    text_style(12.0, muted, false),
                );
            }

            // Peer list
            Text(
                format!("Discovered & Tailscale Peers ({})", state.peers.len()),
                Modifier::empty(),
                text_style(12.0, muted, true),
            );

            if state.peers.is_empty() {
                Box(
                    Modifier::empty()
                        .fill_max_width()
                        .background(card_bg)
                        .rounded_corners(10.0)
                        .padding(20.0),
                    BoxSpec::new().content_alignment(Alignment::CENTER),
                    move || {
                        Text(
                            "No online CranDesk hosts found yet. Press Scan or enter a LAN / Tailscale IP above.",
                            Modifier::empty(),
                            text_style(13.0, muted, false),
                        );
                    },
                );
            } else {
                for peer in state.peers.iter().cloned() {
                    let h = host.clone();
                    Row(
                        Modifier::empty()
                            .fill_max_width()
                            .background(card_bg)
                            .rounded_corners(10.0)
                            .padding(12.0)
                            .clickable({
                                let ep = peer.endpoint.clone();
                                move |_pt| h.0.on_connect(ep.clone())
                            }),
                        RowSpec::new()
                            .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                            .vertical_alignment(VerticalAlignment::CenterVertically),
                        move || {
                            Column(
                                Modifier::empty().weight(1.0),
                                ColumnSpec::new()
                                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                                    .horizontal_alignment(HorizontalAlignment::Start),
                                {
                                    let p = peer.clone();
                                    move || {
                                        let name_col = if p.online { Color::WHITE } else { muted };
                                        Text(
                                            p.name.clone(),
                                            Modifier::empty(),
                                            text_style(15.0, name_col, true),
                                        );
                                        Text(
                                            p.endpoint.clone(),
                                            Modifier::empty(),
                                            text_style(12.0, muted, false),
                                        );
                                    }
                                },
                            );
                            Row(
                                Modifier::empty(),
                                RowSpec::new()
                                    .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                                    .vertical_alignment(VerticalAlignment::CenterVertically),
                                {
                                    let p = peer.clone();
                                    move || {
                                        if let Some(kind) = p.path_kind {
                                            let badge_col = match kind {
                                                PathKind::Thunderbolt | PathKind::Lan => {
                                                    Color::rgba(0.14, 0.34, 0.24, 1.0)
                                                }
                                                PathKind::Wifi => Color::rgba(0.18, 0.26, 0.40, 1.0),
                                                PathKind::Tailscale => Color::rgba(0.26, 0.20, 0.42, 1.0),
                                                PathKind::Other => Color::rgba(0.22, 0.24, 0.30, 1.0),
                                            };
                                            Box(
                                                Modifier::empty()
                                                    .background(badge_col)
                                                    .rounded_corners(6.0)
                                                    .padding_symmetric(8.0, 4.0),
                                                BoxSpec::new().content_alignment(Alignment::CENTER),
                                                move || {
                                                    Text(
                                                        kind.label(),
                                                        Modifier::empty(),
                                                        text_style(11.0, Color::WHITE, true),
                                                    );
                                                },
                                            );
                                        }
                                        if let Some(rtt) = p.rtt_ms {
                                            let col = if rtt < 2.0 {
                                                green
                                            } else if rtt < 10.0 {
                                                cyan
                                            } else {
                                                amber
                                            };
                                            Text(
                                                format!("{rtt:.1} ms"),
                                                Modifier::empty(),
                                                text_style(12.0, col, true),
                                            );
                                        } else if !p.online {
                                            Text(
                                                "saved",
                                                Modifier::empty(),
                                                text_style(11.0, muted, false),
                                            );
                                        }
                                    }
                                },
                            );
                        },
                    );
                }
            }

            if !state.trusted_peers.is_empty() {
                Text(
                    format!("Trusted Peers — Permissions on This PC ({})", state.trusted_peers.len()),
                    Modifier::empty(),
                    text_style(12.0, muted, true),
                );
                for tp in state.trusted_peers.iter().cloned() {
                    let h = host.clone();
                    Row(
                        Modifier::empty()
                            .fill_max_width()
                            .background(card_bg)
                            .rounded_corners(10.0)
                            .padding(12.0),
                        RowSpec::new()
                            .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                            .vertical_alignment(VerticalAlignment::CenterVertically),
                        move || {
                            Column(
                                Modifier::empty().weight(1.0),
                                ColumnSpec::new()
                                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                                    .horizontal_alignment(HorizontalAlignment::Start),
                                {
                                    let p = tp.clone();
                                    move || {
                                        Text(
                                            p.name.clone(),
                                            Modifier::empty(),
                                            text_style(14.0, Color::WHITE, true),
                                        );
                                        let sub = if p.last_addr.is_empty() {
                                            "paired peer".to_owned()
                                        } else {
                                            p.last_addr.clone()
                                        };
                                        Text(
                                            sub,
                                            Modifier::empty(),
                                            text_style(11.0, muted, false),
                                        );
                                    }
                                },
                            );
                            let h_tog = h.clone();
                            let pk_tog = tp.pubkey_hex.clone();
                            let allowed = tp.allow_control;
                            Box(
                                Modifier::empty()
                                    .background(if allowed { green } else { Color::rgba(0.24, 0.27, 0.34, 1.0) })
                                    .rounded_corners(6.0)
                                    .padding_symmetric(10.0, 6.0)
                                    .clickable(move |_pt| h_tog.0.on_set_peer_control(pk_tog.clone(), !allowed)),
                                BoxSpec::new().content_alignment(Alignment::CENTER),
                                move || {
                                    let lbl = if allowed {
                                        "Allow this peer to use my PC: ON"
                                    } else {
                                        "Allow this peer to use my PC: OFF"
                                    };
                                    Text(
                                        lbl,
                                        Modifier::empty(),
                                        text_style(11.0, Color::WHITE, true),
                                    );
                                },
                            );
                            let h_rev = h.clone();
                            let pk_rev = tp.pubkey_hex.clone();
                            Box(
                                Modifier::empty()
                                    .background(Color::rgba(0.55, 0.18, 0.18, 1.0))
                                    .rounded_corners(6.0)
                                    .padding_symmetric(10.0, 6.0)
                                    .clickable(move |_pt| h_rev.0.on_revoke_peer(pk_rev.clone())),
                                BoxSpec::new().content_alignment(Alignment::CENTER),
                                || {
                                    Text(
                                        "Forget",
                                        Modifier::empty(),
                                        text_style(11.0, Color::WHITE, false),
                                    );
                                },
                            );
                        },
                    );
                }
            }
        },
    );
}

#[composable]
fn ApprovalBanner(host: DeskHostHandle, req: PendingApprovalUi) {
    let bg = Color::rgba(0.16, 0.20, 0.30, 0.96);
    let green = Color::rgba(0.20, 0.72, 0.42, 1.0);
    let blue = Color::rgba(0.24, 0.56, 0.92, 1.0);
    let red = Color::rgba(0.68, 0.20, 0.20, 1.0);
    let muted = Color::rgba(0.76, 0.80, 0.88, 1.0);
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(bg)
            .rounded_corners(10.0)
            .padding(12.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            Column(
                Modifier::empty().weight(1.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                {
                    let r = req.clone();
                    move || {
                        Text(
                            format!("Approve connection from {}?", r.name),
                            Modifier::empty(),
                            text_style(13.0, Color::WHITE, true),
                        );
                        Text(
                            format!("{}  •  Code: {}", r.peer_addr, r.code_display),
                            Modifier::empty(),
                            text_style(11.0, muted, false),
                        );
                    }
                },
            );
            let h1 = host.clone();
            let id1 = req.id.clone();
            Box(
                Modifier::empty()
                    .background(green)
                    .rounded_corners(6.0)
                    .padding_symmetric(10.0, 6.0)
                    .clickable(move |_pt| h1.0.on_approve_peer(id1.clone(), true)),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "Allow + Control",
                        Modifier::empty(),
                        text_style(11.0, Color::WHITE, true),
                    );
                },
            );
            let h2 = host.clone();
            let id2 = req.id.clone();
            Box(
                Modifier::empty()
                    .background(blue)
                    .rounded_corners(6.0)
                    .padding_symmetric(10.0, 6.0)
                    .clickable(move |_pt| h2.0.on_approve_peer(id2.clone(), false)),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "View Only",
                        Modifier::empty(),
                        text_style(11.0, Color::WHITE, true),
                    );
                },
            );
            let h3 = host.clone();
            let id3 = req.id.clone();
            Box(
                Modifier::empty()
                    .background(red)
                    .rounded_corners(6.0)
                    .padding_symmetric(10.0, 6.0)
                    .clickable(move |_pt| h3.0.on_deny_peer(id3.clone())),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "Deny",
                        Modifier::empty(),
                        text_style(11.0, Color::WHITE, true),
                    );
                },
            );
        },
    );
}

#[composable]
#[cfg(feature = "video")]
fn VideoSurfaceLayer(frames: cranpose::DecodedFrames) {
    cranpose::PlayerSurfaceIntake(
        frames,
        Modifier::empty().fill_max_size(),
        ContentScale::Fit,
        |queue, presenter| {
            let mut newest = None;
            while let Some(frame) = queue.next_frame() {
                newest = Some(frame);
            }
            if let Some(frame) = newest {
                let _ = presenter.present(frame, None);
            }
        },
    );
}

#[composable]
#[cfg(not(feature = "video"))]
fn VideoSurfaceLayer(_frames: cranpose::DecodedFrames) {}

#[composable]
fn ViewerScreen(
    host: DeskHostHandle,
    state: DeskUiState,
    hud_visible: cranpose_core::MutableState<bool>,
) {
    let frame = host.0.current_frame();
    let cursor = host.0.cursor_overlay();
    let hud_bg = Color::rgba(0.05, 0.06, 0.08, 0.82);
    let accent = Color::rgba(0.24, 0.62, 1.0, 1.0);
    let green = Color::rgba(0.20, 0.86, 0.48, 1.0);
    let cyan = Color::rgba(0.28, 0.78, 0.96, 1.0);
    let warn = Color::rgba(0.96, 0.70, 0.20, 1.0);
    let (fw, fh) = (state.frame_size.0.max(1) as f32, state.frame_size.1.max(1) as f32);
    let view_size = remember(|| std::cell::Cell::new((1280.0f32, 720.0f32)));
    let show_hud = hud_visible.get();
    let top_pad = 10.0 + state.safe_top_dp;

    BoxWithConstraints(
        Modifier::empty().fill_max_size().background(Color::BLACK),
        move |bwc| {
            let cs = bwc.constraints();
            if cs.max_width.is_finite() && cs.max_height.is_finite() && cs.max_width > 1.0 && cs.max_height > 1.0 {
                view_size.with(|c| c.set((cs.max_width, cs.max_height)));
            }
            let frame = frame.clone();
            let cursor = cursor.clone();
            let state = state.clone();
            let host = host.clone();
            let hud_visible = hud_visible.clone();
            let view_size = view_size.clone();
            Box(
                Modifier::empty()
                    .fill_max_size()
                    .on_preview_key_event({
                        let h = host.clone();
                        move |event| {
                            let pressed = matches!(event.type_(), KeyEventType::KeyDown);
                            if let Some((key, modifiers)) = map_key(event) {
                                h.0.on_input(InputAction::Key {
                                    key,
                                    pressed,
                                    modifiers,
                                });
                                return true;
                            }
                            if pressed && event.has_text() {
                                h.0.on_input(InputAction::Text {
                                    text: event.text().to_owned(),
                                });
                                return true;
                            }
                            false
                        }
                    })
                    .pointer_input((fw as u32, fh as u32), {
                        let h = host.clone();
                        let vs = view_size.with(Clone::clone);
                        move |scope| {
                            let h = h.clone();
                            let vs = vs.clone();
                            async move {
                                scope
                                    .await_pointer_event_scope(|ev_scope| async move {
                                        loop {
                                            let event = ev_scope.await_pointer_event().await;
                                            let sz = ev_scope.size();
                                            let (vw, vh) = if sz.width > 1.0 && sz.height > 1.0 {
                                                vs.set((sz.width, sz.height));
                                                (sz.width, sz.height)
                                            } else {
                                                vs.get()
                                            };
                                            let (nx, ny) = map_pointer(
                                                event.position.x,
                                                event.position.y,
                                                vw,
                                                vh,
                                                fw,
                                                fh,
                                            );
                                            match event.kind {
                                                PointerEventKind::Move => {
                                                    h.0.on_input(InputAction::PointerMoveAbs { x: nx, y: ny });
                                                }
                                                PointerEventKind::Down => {
                                                    h.0.on_input(InputAction::PointerButton {
                                                        button: MouseButton::Left,
                                                        pressed: true,
                                                        x: nx,
                                                        y: ny,
                                                    });
                                                }
                                                PointerEventKind::Up => {
                                                    h.0.on_input(InputAction::PointerButton {
                                                        button: MouseButton::Left,
                                                        pressed: false,
                                                        x: nx,
                                                        y: ny,
                                                    });
                                                }
                                                PointerEventKind::ButtonDown(btn) => {
                                                    h.0.on_input(InputAction::PointerButton {
                                                        button: map_mouse_button(btn),
                                                        pressed: true,
                                                        x: nx,
                                                        y: ny,
                                                    });
                                                }
                                                PointerEventKind::ButtonUp(btn) => {
                                                    h.0.on_input(InputAction::PointerButton {
                                                        button: map_mouse_button(btn),
                                                        pressed: false,
                                                        x: nx,
                                                        y: ny,
                                                    });
                                                }
                                                PointerEventKind::Scroll => {
                                                    h.0.on_input(InputAction::Scroll {
                                                        dx: event.scroll_delta.x,
                                                        dy: event.scroll_delta.y,
                                                    });
                                                }
                                                _ => {}
                                            }
                                        }
                                    })
                                    .await;
                            }
                        }
                    }),
                BoxSpec::new().content_alignment(Alignment::TOP_START),
                move || {
                    let hw_frames = if state.using_hw_video {
                        host.0.video_frames()
                    } else {
                        None
                    };
                    if let Some(frames) = hw_frames {
                        VideoSurfaceLayer(frames);
                    } else if let Some(bmp) = frame.clone() {
                        Image(
                            BitmapPainter(bmp),
                            Some("Remote desktop".into()),
                            Modifier::empty().fill_max_size(),
                            Alignment::CENTER,
                            ContentScale::Fit,
                            1.0,
                            None,
                        );
                    } else {
                        Box(
                            Modifier::empty().fill_max_size(),
                            BoxSpec::new().content_alignment(Alignment::CENTER),
                            || {
                                Text(
                                    "Waiting for first frame...",
                                    Modifier::empty(),
                                    text_style(14.0, Color::WHITE, false),
                                );
                            },
                        );
                    }

                    // Local instant cursor indicator mapped cleanly inside the fitted remote rect.
                    if let Some((cx_norm, cy_norm, _bmp)) = &cursor {
                        let (vw, vh) = view_size.with(|c| c.get());
                        let (ox, oy, rw, rh) = fit_rect(vw, vh, fw, fh);
                        let sx = ox + cx_norm.clamp(0.0, 1.0) * rw;
                        let sy = oy + cy_norm.clamp(0.0, 1.0) * rh;
                        Box(
                            Modifier::empty()
                                .offset(sx - 3.0, sy - 3.0)
                                .size(Size::new(6.0, 6.0))
                                .background(Color::rgba(1.0, 1.0, 1.0, 0.92))
                                .rounded_corners(3.0),
                            BoxSpec::new().content_alignment(Alignment::CENTER),
                            || {},
                        );
                    }

                    if !state.pending_approvals.is_empty() {
                        Box(
                            Modifier::empty().fill_max_width().padding_symmetric(10.0, top_pad + 56.0),
                            BoxSpec::new().content_alignment(Alignment::TOP_START),
                            {
                                let h = host.clone();
                                let reqs = state.pending_approvals.clone();
                                move || {
                                    Column(
                                        Modifier::empty().fill_max_width(),
                                        ColumnSpec::new()
                                            .vertical_arrangement(LinearArrangement::spaced_by(8.0))
                                            .horizontal_alignment(HorizontalAlignment::Start),
                                        {
                                            let h = h.clone();
                                            let reqs = reqs.clone();
                                            move || {
                                                for req in reqs.iter().cloned() {
                                                    ApprovalBanner(h.clone(), req);
                                                }
                                            }
                                        },
                                    );
                                }
                            },
                        );
                    }

            // Compact live latency HUD bar
            if show_hud {
                let s = state.stats;
                let path_lbl = state.active_path.map_or("—", PathKind::label);
                let e2e_col = if s.total_e2e_ms <= 5.0 {
                    green
                } else if s.total_e2e_ms <= 15.0 {
                    cyan
                } else {
                    warn
                };
                Box(
                    Modifier::empty().padding_symmetric(10.0, top_pad),
                    BoxSpec::new().content_alignment(Alignment::TOP_START),
                    {
                        let h = host.clone();
                        let name = state.connected_name.clone().unwrap_or_default();
                        let codec = state.active_codec;
                        let hv = hud_visible.clone();
                        move || {
                            Column(
                                Modifier::empty()
                                    .background(hud_bg)
                                    .rounded_corners(8.0)
                                    .padding_symmetric(10.0, 6.0),
                                ColumnSpec::new()
                                    .vertical_arrangement(LinearArrangement::spaced_by(5.0))
                                    .horizontal_alignment(HorizontalAlignment::Start),
                                {
                                    let h = h.clone();
                                    let name = name.clone();
                                    let hv = hv.clone();
                                    move || {
                                        Row(
                                            Modifier::empty(),
                                            RowSpec::new()
                                                .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                                                .vertical_alignment(VerticalAlignment::CenterVertically),
                                            {
                                                let name = name.clone();
                                                move || {
                                                    Text(
                                                        format!("{name} [{path_lbl}]"),
                                                        Modifier::empty(),
                                                        text_style(11.0, Color::WHITE, true),
                                                    );
                                                    Text(
                                                        format!(
                                                            "{:.1}ms p95:{:.1}  RTT:{:.2}  {:.0}fps  {:.1}Mb",
                                                            s.total_e2e_ms,
                                                            s.p95_e2e_ms,
                                                            s.rtt_ms,
                                                            s.fps,
                                                            s.mbps
                                                        ),
                                                        Modifier::empty(),
                                                        text_style(10.0, e2e_col, false),
                                                    );
                                                }
                                            },
                                        );
                                        Row(
                                            Modifier::empty(),
                                            RowSpec::new()
                                                .horizontal_arrangement(LinearArrangement::spaced_by(6.0))
                                                .vertical_alignment(VerticalAlignment::CenterVertically),
                                            {
                                                let h = h.clone();
                                                let hv = hv.clone();
                                                move || {
                                                    for mode in [
                                                        CodecMode::Auto,
                                                        CodecMode::Tiles,
                                                        CodecMode::H264,
                                                        CodecMode::Hevc,
                                                    ] {
                                                        let hc = h.clone();
                                                        let active = mode == codec;
                                                        Box(
                                                            Modifier::empty()
                                                                .background(if active {
                                                                    accent
                                                                } else {
                                                                    Color::rgba(0.22, 0.24, 0.30, 0.9)
                                                                })
                                                                .rounded_corners(4.0)
                                                                .padding_symmetric(6.0, 3.0)
                                                                .clickable(move |_pt| hc.0.on_set_codec(mode)),
                                                            BoxSpec::new().content_alignment(Alignment::CENTER),
                                                            move || {
                                                                Text(
                                                                    mode.label(),
                                                                    Modifier::empty(),
                                                                    text_style(10.0, Color::WHITE, active),
                                                                );
                                                            },
                                                        );
                                                    }
                                                    Box(
                                                        Modifier::empty()
                                                            .background(Color::rgba(0.22, 0.24, 0.30, 0.9))
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let hk = h.clone();
                                                                move |_pt| hk.0.on_request_keyframe()
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {
                                                            Text(
                                                                "KF",
                                                                Modifier::empty(),
                                                                text_style(10.0, Color::WHITE, false),
                                                            );
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(Color::rgba(0.22, 0.24, 0.30, 0.9))
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let hv = hv.clone();
                                                                move |_pt| hv.set(false)
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {
                                                            Text(
                                                                "Hide",
                                                                Modifier::empty(),
                                                                text_style(10.0, Color::WHITE, false),
                                                            );
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(Color::rgba(0.65, 0.18, 0.18, 0.9))
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(8.0, 3.0)
                                                            .clickable({
                                                                let hd = h.clone();
                                                                move |_pt| hd.0.on_disconnect()
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {
                                                            Text(
                                                                "Disconnect",
                                                                Modifier::empty(),
                                                                text_style(10.0, Color::WHITE, true),
                                                            );
                                                        },
                                                    );
                                                }
                                            },
                                        );
                                    }
                                },
                            );
                        }
                    },
                );
            } else {
                Box(
                    Modifier::empty()
                        .padding_symmetric(10.0, top_pad)
                        .background(Color::rgba(0.05, 0.06, 0.08, 0.65))
                        .rounded_corners(6.0)
                        .padding_symmetric(8.0, 4.0)
                        .clickable({
                            let hv = hud_visible.clone();
                            move |_pt| hv.set(true)
                        }),
                    BoxSpec::new().content_alignment(Alignment::CENTER),
                    || {
                        Text("HUD", Modifier::empty(), text_style(10.0, Color::WHITE, true));
                    },
                );
            }
        },
            );
        },
    );
}
