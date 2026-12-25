//! Shared Cranpose UI for CranDesk across macOS, Linux, CranOS, iOS, and Android.
//!
//! Uses a thin [`DeskUiHost`] adapter (matching `cranvr-menu-ui::CranvrUiHost`) so the exact same
//! composables run inside CranOS's bare-metal kernel, macOS/Linux desktop windows, iOS, and Android.

use cranpose::prelude::*;
use cranpose::text::{FontWeight, TextUnit};
use cranpose_core::{LaunchedEffect, delay, mutableStateOf, remember};
use cranpose_ui::{
    Alignment, BitmapPainter, BoxSpec, Color, ColumnSpec, ContentScale, HorizontalAlignment,
    ImageBitmap, LinearArrangement, Modifier, PointerEventKind, RowSpec, Size, TextFieldState,
    VerticalAlignment,
};
use crandesk_core::LatencySnapshot;
use crandesk_proto::message::{CodecMode, InputAction, MouseButton, PathKind};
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

/// Snapshot of the live viewer/lobby state pulled into Cranpose composition.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeskUiState {
    pub self_name: String,
    pub host_running: bool,
    pub host_port: u16,
    pub peers: Vec<PeerCard>,
    pub connected_name: Option<String>,
    pub active_path: Option<PathKind>,
    pub active_addr: String,
    pub active_codec: CodecMode,
    pub frame_size: (u32, u32),
    pub stats: LatencySnapshot,
    pub status_line: String,
    pub show_hud: bool,
}

/// Platform adapter backing [`CranDeskApp`].
pub trait DeskUiHost {
    fn state(&self) -> DeskUiState;
    fn current_frame(&self) -> Option<ImageBitmap>;
    fn cursor_overlay(&self) -> Option<(f32, f32, Option<ImageBitmap>)>;
    fn on_refresh_peers(&self);
    fn on_connect(&self, endpoint: String);
    fn on_disconnect(&self);
    fn on_toggle_host(&self);
    fn on_set_codec(&self, codec: CodecMode);
    fn on_request_keyframe(&self);
    fn on_input(&self, action: InputAction);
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

#[composable]
pub fn CranDeskApp(host: DeskHostHandle) {
    let tick = mutableStateOf(0u64);
    let state = host.0.state();
    let active = state.connected_name.is_some();

    // Poll smoothly at high rate while viewing a remote screen, gently while in lobby.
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
    let bg = Color::rgba(0.06, 0.07, 0.09, 1.0);

    Box(
        Modifier::empty().fill_max_size().background(bg),
        BoxSpec::new().content_alignment(Alignment::TOP_START),
        move || {
            if state.connected_name.is_some() {
                ViewerScreen(host.clone(), state.clone());
            } else {
                LobbyScreen(host.clone(), state.clone(), manual_addr.clone());
            }
        },
    );
}

#[composable]
fn LobbyScreen(host: DeskHostHandle, state: DeskUiState, manual_addr: TextFieldState) {
    let card_bg = Color::rgba(0.11, 0.125, 0.16, 1.0);
    let accent = Color::rgba(0.24, 0.62, 1.0, 1.0);
    let green = Color::rgba(0.20, 0.78, 0.45, 1.0);
    let muted = Color::rgba(0.62, 0.66, 0.74, 1.0);
    let button_bg = Color::rgba(0.20, 0.23, 0.29, 1.0);

    Column(
        Modifier::empty().fill_max_size().padding(20.0),
        ColumnSpec::new()
            .vertical_arrangement(LinearArrangement::spaced_by(14.0))
            .horizontal_alignment(HorizontalAlignment::Start),
        move || {
            // Header
            Row(
                Modifier::empty().fill_max_width(),
                RowSpec::new()
                    .horizontal_arrangement(LinearArrangement::SpaceBetween)
                    .vertical_alignment(VerticalAlignment::CenterVertically),
                {
                    let host = host.clone();
                    let name = state.self_name.clone();
                    let running = state.host_running;
                    let port = state.host_port;
                    move || {
                        Column(
                            Modifier::empty(),
                            ColumnSpec::new()
                                .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                                .horizontal_alignment(HorizontalAlignment::Start),
                            {
                                let name = name.clone();
                                move || {
                                    Text(
                                        "CranDesk",
                                        Modifier::empty(),
                                        text_style(24.0, Color::WHITE, true),
                                    );
                                    Text(
                                        format!("Direct LAN & Tailscale  •  {name}  •  port {port}"),
                                        Modifier::empty(),
                                        text_style(12.0, muted, false),
                                    );
                                }
                            },
                        );
                        Row(
                            Modifier::empty(),
                            RowSpec::new()
                                .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                                .vertical_alignment(VerticalAlignment::CenterVertically),
                            {
                                let host = host.clone();
                                move || {
                                    let label = if running { "Sharing: ON" } else { "Share Screen" };
                                    let pill_col = if running { green } else { button_bg };
                                    Box(
                                        Modifier::empty()
                                            .background(pill_col)
                                            .rounded_corners(8.0)
                                            .padding_symmetric(14.0, 8.0)
                                            .clickable({
                                                let h = host.clone();
                                                move |_pt| h.0.on_toggle_host()
                                            }),
                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                        move || {
                                            Text(
                                                label,
                                                Modifier::empty(),
                                                text_style(13.0, Color::WHITE, true),
                                            );
                                        },
                                    );
                                    Box(
                                        Modifier::empty()
                                            .background(button_bg)
                                            .rounded_corners(8.0)
                                            .padding_symmetric(14.0, 8.0)
                                            .clickable({
                                                let h = host.clone();
                                                move |_pt| h.0.on_refresh_peers()
                                            }),
                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                        || {
                                            Text(
                                                "Scan",
                                                Modifier::empty(),
                                                text_style(13.0, Color::WHITE, false),
                                            );
                                        },
                                    );
                                }
                            },
                        );
                    }
                },
            );

            // Direct connect row (Tailscale IP, cross-subnet LAN IP, or hostname:port)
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
                                .background(Color::rgba(0.07, 0.08, 0.11, 1.0))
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

            if !state.status_line.is_empty() {
                Text(
                    state.status_line.clone(),
                    Modifier::empty(),
                    text_style(12.0, muted, false),
                );
            }

            // Peer list
            Text(
                format!("Discovered & Paired Peers ({})", state.peers.len()),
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
                            "No LAN peers found yet. Press Scan or enter a LAN / Tailscale IP above.",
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
                            .horizontal_arrangement(LinearArrangement::SpaceBetween)
                            .vertical_alignment(VerticalAlignment::CenterVertically),
                        move || {
                            Column(
                                Modifier::empty(),
                                ColumnSpec::new()
                                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                                    .horizontal_alignment(HorizontalAlignment::Start),
                                {
                                    let p = peer.clone();
                                    move || {
                                        Text(
                                            p.name.clone(),
                                            Modifier::empty(),
                                            text_style(15.0, Color::WHITE, true),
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
                                            Box(
                                                Modifier::empty()
                                                    .background(Color::rgba(0.18, 0.25, 0.38, 1.0))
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
                                            } else {
                                                Color::rgba(0.95, 0.72, 0.22, 1.0)
                                            };
                                            Text(
                                                format!("{rtt:.1} ms"),
                                                Modifier::empty(),
                                                text_style(12.0, col, false),
                                            );
                                        }
                                    }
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
fn ViewerScreen(host: DeskHostHandle, state: DeskUiState) {
    let frame = host.0.current_frame();
    let cursor = host.0.cursor_overlay();
    let hud_bg = Color::rgba(0.05, 0.06, 0.08, 0.78);
    let accent = Color::rgba(0.24, 0.62, 1.0, 1.0);
    let green = Color::rgba(0.20, 0.85, 0.48, 1.0);
    let warn = Color::rgba(0.96, 0.70, 0.20, 1.0);

    Box(
        Modifier::empty()
            .fill_max_size()
            .background(Color::BLACK)
            .pointer_input((), {
                let h = host.clone();
                move |scope| {
                    let h = h.clone();
                    async move {
                        scope
                            .await_pointer_event_scope(|ev_scope| async move {
                                loop {
                                    let event = ev_scope.await_pointer_event().await;
                                    let sz = ev_scope.size();
                                    let w = sz.width.max(1.0);
                                    let hgt = sz.height.max(1.0);
                                    let nx = (event.position.x / w).clamp(0.0, 1.0);
                                    let ny = (event.position.y / hgt).clamp(0.0, 1.0);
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
            if let Some(bmp) = frame.clone() {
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

            // Local instant cursor dot (decoupled from host video/tile latency).
            if let Some((cx, cy, _bmp)) = &cursor {
                Box(
                    Modifier::empty()
                        .offset(*cx, *cy)
                        .size(Size::new(8.0, 8.0))
                        .background(Color::rgba(1.0, 1.0, 1.0, 0.92))
                        .rounded_corners(4.0),
                    BoxSpec::new().content_alignment(Alignment::CENTER),
                    || {},
                );
            }

            // Compact live latency HUD bar
            if state.show_hud {
                let s = state.stats;
                let path_lbl = state.active_path.map_or("—", PathKind::label);
                let e2e_col = if s.total_e2e_ms <= 5.0 { green } else { warn };
                Row(
                    Modifier::empty()
                        .padding(10.0)
                        .background(hud_bg)
                        .rounded_corners(8.0)
                        .padding_symmetric(10.0, 6.0),
                    RowSpec::new()
                        .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                        .vertical_alignment(VerticalAlignment::CenterVertically),
                    {
                        let h = host.clone();
                        let name = state.connected_name.clone().unwrap_or_default();
                        let codec = state.active_codec;
                        move || {
                            Text(
                                format!("{name} [{path_lbl}]"),
                                Modifier::empty(),
                                text_style(11.0, Color::WHITE, true),
                            );
                            Text(
                                format!(
                                    "E2E {:.1}ms (p95 {:.1})  RTT {:.2}ms  Enc {:.2}ms  Dec {:.2}ms  {:.0} fps  {:.1} Mbps",
                                    s.total_e2e_ms,
                                    s.p95_e2e_ms,
                                    s.rtt_ms,
                                    s.encode_ms,
                                    s.decode_ms,
                                    s.fps,
                                    s.mbps
                                ),
                                Modifier::empty(),
                                text_style(11.0, e2e_col, false),
                            );
                            for mode in [CodecMode::Auto, CodecMode::Tiles, CodecMode::H264, CodecMode::Hevc] {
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
