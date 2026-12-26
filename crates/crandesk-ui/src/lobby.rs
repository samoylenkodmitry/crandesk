//! Redesigned adaptive Lobby UI for CranDesk across desktop (macOS/Linux/Windows/CranOS)
//! and mobile (iOS/Android).

use cranpose::liquid::prelude::*;
use cranpose::prelude::*;
use cranpose_ui::{
    Alignment, Axis, BasicTextFieldDecorated, BasicTextFieldOptions, BoxSpec, BoxWithConstraints,
    Color, ColumnSpec, HorizontalAlignment, ImeAction, KeyboardActionHandler,
    KeyboardCapitalization, KeyboardOptions, KeyboardType, LinearArrangement, Modifier,
    RoundedCornerShape, RowSpec, ScrollState, Size, TextFieldLineLimits, TextFieldState,
    VerticalAlignment, local_safe_area_insets,
    widgets::{Scrollbar, ScrollbarColors, ScrollbarSpec},
};
use crandesk_proto::message::PathKind;

use crate::icons::{self, Glyph};
use crate::theme::{DeskPalette, HudCircleButton, StatusDot, hud_dock_glass, text_style};
use crate::{DeskHostHandle, DeskUiState, PeerCard, PendingApprovalUi};

#[composable]
fn SectionHeader(title: String, count: Option<usize>, hint: Option<String>) {
    Row(
        Modifier::empty()
            .fill_max_width()
            .padding_each(4.0, 6.0, 4.0, 2.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            Text(
                title.clone(),
                Modifier::empty(),
                text_style(11.0, DeskPalette::TEXT_SECONDARY, true),
            );
            if let Some(n) = count {
                Box(
                    Modifier::empty()
                        .background(DeskPalette::SURFACE_PILL)
                        .rounded_corners(8.0)
                        .padding_symmetric(6.0, 1.5),
                    BoxSpec::new().content_alignment(Alignment::CENTER),
                    move || {
                        Text(
                            n.to_string(),
                            Modifier::empty(),
                            text_style(10.0, DeskPalette::TEXT_PRIMARY, true),
                        );
                    },
                );
            }
            if let Some(h) = hint.clone() {
                Text(
                    h,
                    Modifier::empty(),
                    text_style(11.0, DeskPalette::TEXT_MUTED, false),
                );
            }
        },
    );
}

#[composable]
fn LeadingIconBadge(
    icon: &'static str,
    bg: Color,
    border: Color,
    fg: Color,
    dot: Option<Color>,
) {
    Box(
        Modifier::empty()
            .size(Size::new(38.0, 38.0))
            .background(bg)
            .border(1.0, border, RoundedCornerShape::uniform(11.0))
            .rounded_corners(11.0),
        BoxSpec::new().content_alignment(Alignment::CENTER),
        move || {
            Glyph(icon, 18.0, fg);
            if let Some(dot_col) = dot {
                Box(
                    Modifier::empty()
                        .fill_max_size()
                        .padding_each(0.0, 0.0, 3.0, 3.0),
                    BoxSpec::new().content_alignment(Alignment::BOTTOM_END),
                    move || {
                        Box(
                            Modifier::empty()
                                .size(Size::new(9.0, 9.0))
                                .background(DeskPalette::CANVAS_BG)
                                .rounded_corners(4.5),
                            BoxSpec::new().content_alignment(Alignment::CENTER),
                            move || {
                                StatusDot(6.5, dot_col);
                            },
                        );
                    },
                );
            }
        },
    );
}

#[composable]
pub(crate) fn LobbyScreen(
    host: DeskHostHandle,
    state: DeskUiState,
    manual_addr: TextFieldState,
) {
    let safe_top = local_safe_area_insets().current().top.max(state.safe_top_dp);
    let safe_bottom = local_safe_area_insets().current().bottom.max(0.0);
    let scroll_state = remember(|| ScrollState::new(0.0)).with(Clone::clone);
    let submit_action = remember({
        let h = host.clone();
        let st = manual_addr.clone();
        move || {
            KeyboardActionHandler::new(move |_scope| {
                let ep = st.text().trim().to_owned();
                if !ep.is_empty() {
                    h.0.on_connect(ep);
                }
            })
        }
    })
    .with(Clone::clone);

    BoxWithConstraints(
        Modifier::empty()
            .fill_max_size()
            .background(DeskPalette::CANVAS_BG),
        move |bwc| {
            let max_w = bwc.constraints().max_width;
            let compact = max_w.is_finite() && max_w < 540.0;
            let h_pad = if compact { 14.0 } else { 22.0 };
            let content_max_w = if max_w.is_finite() {
                (max_w - h_pad * 2.0).clamp(240.0, 820.0)
            } else {
                820.0
            };

            let host = host.clone();
            let state = state.clone();
            let manual_addr = manual_addr.clone();
            let scroll_state = scroll_state.clone();
            let submit_action = submit_action.clone();

            Column(
                Modifier::empty().fill_max_size(),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::Start)
                    .horizontal_alignment(HorizontalAlignment::CenterHorizontally),
                move || {
                    // Pinned frosted header bar
                    Box(
                        Modifier::empty()
                            .fill_max_width()
                            .background(DeskPalette::HEADER_BG)
                            .padding_each(h_pad, 12.0 + safe_top, h_pad, 12.0),
                        BoxSpec::new().content_alignment(Alignment::CENTER),
                        {
                            let host = host.clone();
                            let name = state.self_name.clone();
                            let ip = state.self_ip.clone();
                            let running = state.host_running;
                            let port = state.host_port;
                            let autostart_supported = state.autostart_supported;
                            let autostart_enabled = state.autostart_enabled;
                            move || {
                                Row(
                                    Modifier::empty().width_in(0.0, content_max_w).fill_max_width(),
                                    RowSpec::new()
                                        .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                                        .vertical_alignment(VerticalAlignment::CenterVertically),
                                    {
                                        let host = host.clone();
                                        let name = name.clone();
                                        let ip = ip.clone();
                                        move || {
                                            // Brand mark & device subtitle
                                            Row(
                                                Modifier::empty().weight(1.0),
                                                RowSpec::new()
                                                    .horizontal_arrangement(
                                                        LinearArrangement::spaced_by(10.0),
                                                    )
                                                    .vertical_alignment(
                                                        VerticalAlignment::CenterVertically,
                                                    ),
                                                {
                                                    let name = name.clone();
                                                    let ip = ip.clone();
                                                    move || {
                                                        LeadingIconBadge(
                                                            icons::CONTROL_ORB,
                                                            if running {
                                                                DeskPalette::ACCENT_SOFT
                                                            } else {
                                                                DeskPalette::SURFACE_PILL
                                                            },
                                                            if running {
                                                                DeskPalette::ACCENT_BORDER
                                                            } else {
                                                                DeskPalette::BORDER_CARD
                                                            },
                                                            if running {
                                                                DeskPalette::CYAN
                                                            } else {
                                                                DeskPalette::TEXT_SECONDARY
                                                            },
                                                            Some(if running {
                                                                DeskPalette::GREEN
                                                            } else {
                                                                DeskPalette::TEXT_MUTED
                                                            }),
                                                        );
                                                        Column(
                                                            Modifier::empty(),
                                                            ColumnSpec::new()
                                                                .vertical_arrangement(
                                                                    LinearArrangement::spaced_by(
                                                                        2.0,
                                                                    ),
                                                                )
                                                                .horizontal_alignment(
                                                                    HorizontalAlignment::Start,
                                                                ),
                                                            {
                                                                let name = name.clone();
                                                                let ip = ip.clone();
                                                                move || {
                                                                    Text(
                                                                        "CranDesk",
                                                                        Modifier::empty(),
                                                                        text_style(
                                                                            if compact {
                                                                                18.0
                                                                            } else {
                                                                                19.5
                                                                            },
                                                                            DeskPalette::TEXT_PRIMARY,
                                                                            true,
                                                                        ),
                                                                    );
                                                                    let addr_sub = if ip.is_empty()
                                                                    {
                                                                        format!("{name} · :{port}")
                                                                    } else if compact {
                                                                        format!("{ip}:{port}")
                                                                    } else {
                                                                        format!(
                                                                            "{name} · {ip}:{port}"
                                                                        )
                                                                    };
                                                                    Text(
                                                                        addr_sub,
                                                                        Modifier::empty(),
                                                                        text_style(
                                                                            11.5,
                                                                            DeskPalette::TEXT_SECONDARY,
                                                                            false,
                                                                        ),
                                                                    );
                                                                }
                                                            },
                                                        );
                                                    }
                                                },
                                            );

                                            // Header glass action controls
                                            Row(
                                                Modifier::empty(),
                                                RowSpec::new()
                                                    .horizontal_arrangement(
                                                        LinearArrangement::spaced_by(7.0),
                                                    )
                                                    .vertical_alignment(
                                                        VerticalAlignment::CenterVertically,
                                                    ),
                                                {
                                                    let host = host.clone();
                                                    move || {
                                                        let share_lbl = if running {
                                                            "Sharing"
                                                        } else {
                                                            "Share"
                                                        };
                                                        Row(
                                                            Modifier::empty()
                                                                .background(if running {
                                                                    DeskPalette::GREEN_SOFT
                                                                } else {
                                                                    DeskPalette::SURFACE_PILL
                                                                })
                                                                .border(
                                                                    1.0,
                                                                    if running {
                                                                        DeskPalette::GREEN_BORDER
                                                                    } else {
                                                                        DeskPalette::BORDER_CARD
                                                                    },
                                                                    RoundedCornerShape::uniform(
                                                                        18.0,
                                                                    ),
                                                                )
                                                                .rounded_corners(18.0)
                                                                .padding_symmetric(
                                                                    if compact { 10.0 } else { 12.0 },
                                                                    7.0,
                                                                )
                                                                .clickable({
                                                                    let h = host.clone();
                                                                    move |_pt| h.0.on_toggle_host()
                                                                }),
                                                            RowSpec::new()
                                                                .horizontal_arrangement(
                                                                    LinearArrangement::spaced_by(
                                                                        5.0,
                                                                    ),
                                                                )
                                                                .vertical_alignment(
                                                                    VerticalAlignment::CenterVertically,
                                                                ),
                                                            move || {
                                                                Glyph(
                                                                    icons::BROADCAST,
                                                                    14.0,
                                                                    if running {
                                                                        DeskPalette::GREEN
                                                                    } else {
                                                                        DeskPalette::TEXT_SECONDARY
                                                                    },
                                                                );
                                                                Text(
                                                                    share_lbl,
                                                                    Modifier::empty(),
                                                                    text_style(
                                                                        12.0,
                                                                        if running {
                                                                            DeskPalette::GREEN
                                                                        } else {
                                                                            DeskPalette::TEXT_PRIMARY
                                                                        },
                                                                        true,
                                                                    ),
                                                                );
                                                            },
                                                        );

                                                        if autostart_supported {
                                                            Row(
                                                                Modifier::empty()
                                                                    .background(if autostart_enabled
                                                                    {
                                                                        DeskPalette::ACCENT_SOFT
                                                                    } else {
                                                                        DeskPalette::SURFACE_PILL
                                                                    })
                                                                    .border(
                                                                        1.0,
                                                                        if autostart_enabled {
                                                                            DeskPalette::ACCENT_BORDER
                                                                        } else {
                                                                            DeskPalette::BORDER_CARD
                                                                        },
                                                                        RoundedCornerShape::uniform(
                                                                            18.0,
                                                                        ),
                                                                    )
                                                                    .rounded_corners(18.0)
                                                                    .padding_symmetric(11.0, 7.0)
                                                                    .clickable({
                                                                        let h = host.clone();
                                                                        move |_pt| {
                                                                            h.0.on_toggle_autostart(
                                                                            )
                                                                        }
                                                                    }),
                                                                RowSpec::new()
                                                                    .horizontal_arrangement(
                                                                        LinearArrangement::spaced_by(
                                                                            4.0,
                                                                        ),
                                                                    )
                                                                    .vertical_alignment(
                                                                        VerticalAlignment::CenterVertically,
                                                                    ),
                                                                move || {
                                                                    Glyph(
                                                                        icons::BOLT,
                                                                        13.5,
                                                                        if autostart_enabled {
                                                                            DeskPalette::CYAN
                                                                        } else {
                                                                            DeskPalette::TEXT_MUTED
                                                                        },
                                                                    );
                                                                    if !compact {
                                                                        Text(
                                                                            if autostart_enabled {
                                                                                "Autostart"
                                                                            } else {
                                                                                "Auto"
                                                                            },
                                                                            Modifier::empty(),
                                                                            text_style(
                                                                                12.0,
                                                                                if autostart_enabled
                                                                                {
                                                                                    DeskPalette::CYAN
                                                                                } else {
                                                                                    DeskPalette::TEXT_SECONDARY
                                                                                },
                                                                                autostart_enabled,
                                                                            ),
                                                                        );
                                                                    }
                                                                },
                                                            );
                                                        }

                                                        HudCircleButton(
                                                            icons::REFRESH,
                                                            32.0,
                                                            DeskPalette::SURFACE_PILL,
                                                            DeskPalette::BORDER_CARD,
                                                            DeskPalette::TEXT_PRIMARY,
                                                            {
                                                                let h = host.clone();
                                                                move || h.0.on_refresh_peers()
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

                    // Subtle hairline separator
                    Box(
                        Modifier::empty()
                            .fill_max_width()
                            .height(1.0)
                            .background(DeskPalette::BORDER_SUBTLE),
                        BoxSpec::default(),
                        || {},
                    );

                    // Scrollable centered content + trailing scrollbar
                    Box(
                        Modifier::empty().fill_max_width().weight(1.0),
                        BoxSpec::new().content_alignment(Alignment::TOP_CENTER),
                        {
                            let host = host.clone();
                            let state = state.clone();
                            let manual_addr = manual_addr.clone();
                            let scroll_state = scroll_state.clone();
                            let submit_action = submit_action.clone();
                            move || {
                                Column(
                                    Modifier::empty()
                                        .fill_max_size()
                                        .vertical_scroll(scroll_state.clone(), false)
                                        .padding_each(h_pad, 16.0, h_pad + 4.0, 28.0 + safe_bottom),
                                    ColumnSpec::new()
                                        .vertical_arrangement(LinearArrangement::Start)
                                        .horizontal_alignment(
                                            HorizontalAlignment::CenterHorizontally,
                                        ),
                                    {
                                        let host = host.clone();
                                        let state = state.clone();
                                        let manual_addr = manual_addr.clone();
                                        let submit_action = submit_action.clone();
                                        move || {
                                            Column(
                                                Modifier::empty()
                                                    .width_in(0.0, content_max_w)
                                                    .fill_max_width(),
                                                ColumnSpec::new()
                                                    .vertical_arrangement(
                                                        LinearArrangement::spaced_by(12.0),
                                                    )
                                                    .horizontal_alignment(
                                                        HorizontalAlignment::Start,
                                                    ),
                                                {
                                                    let host = host.clone();
                                                    let state = state.clone();
                                                    let manual_addr = manual_addr.clone();
                                                    let submit_action = submit_action.clone();
                                                    move || {
                                                        // 1. Pending first-time approvals
                                                        for req in
                                                            state.pending_approvals.iter().cloned()
                                                        {
                                                            ApprovalBanner(
                                                                host.clone(),
                                                                req,
                                                                compact,
                                                            );
                                                        }

                                                        // 2. Hero Quick Connect capsule
                                                        QuickConnectBar(
                                                            host.clone(),
                                                            manual_addr.clone(),
                                                            submit_action.clone(),
                                                            compact,
                                                        );

                                                        // 3. Inline status pill
                                                        if !state.status_line.is_empty() {
                                                            StatusPill(state.status_line.clone());
                                                        }

                                                        // 4. Mobile bridge & accessibility cards
                                                        if let Some(a11y_ready) =
                                                            state.android_control_ready
                                                        {
                                                            AndroidControlCard(
                                                                host.clone(),
                                                                a11y_ready,
                                                            );
                                                        }
                                                        if let Some(bt_active) =
                                                            state.android_bt_hid_running
                                                        {
                                                            AndroidBtHidCard(
                                                                host.clone(),
                                                                bt_active,
                                                            );
                                                        }
                                                        if state.is_ios {
                                                            IosBtHidCard(
                                                                host.clone(),
                                                                state.ios_hid_bridge.clone(),
                                                            );
                                                        }

                                                        // 5. Online LAN / Tailscale Peers
                                                        let online_peers: Vec<PeerCard> = state
                                                            .peers
                                                            .iter()
                                                            .filter(|p| p.online)
                                                            .cloned()
                                                            .collect();
                                                        let saved_peers: Vec<PeerCard> = state
                                                            .peers
                                                            .iter()
                                                            .filter(|p| !p.online)
                                                            .cloned()
                                                            .collect();

                                                        SectionHeader(
                                                            "ONLINE PEERS".into(),
                                                            Some(online_peers.len()),
                                                            Some("LAN & Tailscale".into()),
                                                        );

                                                        if online_peers.is_empty() {
                                                            EmptyPeersCard(host.clone());
                                                        } else {
                                                            for peer in online_peers {
                                                                PeerRowCard(host.clone(), peer);
                                                            }
                                                        }

                                                        // 6. Desktop USB / ADB Android targets
                                                        if !state.usb_android_devices.is_empty() {
                                                            SectionHeader(
                                                                "USB & ADB ANDROID".into(),
                                                                Some(
                                                                    state.usb_android_devices.len(),
                                                                ),
                                                                Some(
                                                                    "Native 120 Hz + full input"
                                                                        .into(),
                                                                ),
                                                            );
                                                            for dev in state
                                                                .usb_android_devices
                                                                .iter()
                                                                .cloned()
                                                            {
                                                                UsbAndroidRowCard(
                                                                    host.clone(),
                                                                    dev,
                                                                );
                                                            }
                                                        }

                                                        // 7. Offline Saved Peers
                                                        if !saved_peers.is_empty() {
                                                            SectionHeader(
                                                                "SAVED PEERS".into(),
                                                                Some(saved_peers.len()),
                                                                Some("Tap to reconnect".into()),
                                                            );
                                                            for peer in saved_peers {
                                                                PeerRowCard(host.clone(), peer);
                                                            }
                                                        }

                                                        // 8. Trusted Peers — incoming permissions
                                                        if !state.trusted_peers.is_empty() {
                                                            SectionHeader(
                                                                "TRUSTED PEERS".into(),
                                                                Some(state.trusted_peers.len()),
                                                                Some(
                                                                    "Permissions on this device"
                                                                        .into(),
                                                                ),
                                                            );
                                                            for tp in
                                                                state.trusted_peers.iter().cloned()
                                                            {
                                                                TrustedPeerRowCard(
                                                                    host.clone(),
                                                                    tp,
                                                                    compact,
                                                                );
                                                            }
                                                        }
                                                    }
                                                },
                                            );
                                        }
                                    },
                                );

                                // Subtle edge scrollbar (auto-hides when content fits)
                                Box(
                                    Modifier::empty()
                                        .fill_max_size()
                                        .padding_each(0.0, 8.0, 4.0, 8.0),
                                    BoxSpec::new().content_alignment(Alignment::CENTER_END),
                                    {
                                        let scroll_bar_state = scroll_state.clone();
                                        move || {
                                            Scrollbar(
                                                Modifier::empty().fill_max_height().width(8.0),
                                                scroll_bar_state.clone(),
                                                Axis::Vertical,
                                                ScrollbarSpec::default().thickness(5.0).colors(
                                                    ScrollbarColors {
                                                        track: Color::rgba(1.0, 1.0, 1.0, 0.03),
                                                        thumb: Color::rgba(0.68, 0.76, 0.90, 0.30),
                                                        dragged_thumb: Color::rgba(
                                                            0.68, 0.80, 1.0, 0.65,
                                                        ),
                                                    },
                                                ),
                                            );
                                        }
                                    },
                                );
                            }
                        },
                    );
                },
            );
        },
    );
}

#[composable]
fn QuickConnectBar(
    host: DeskHostHandle,
    manual_addr: TextFieldState,
    submit_action: KeyboardActionHandler,
    compact: bool,
) {
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(DeskPalette::CARD_BG)
            .border(1.0, DeskPalette::BORDER_CARD, RoundedCornerShape::uniform(15.0))
            .rounded_corners(15.0)
            .padding_each(12.0, 8.0, 8.0, 8.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            Glyph(icons::LINK_CONNECT, 16.0, DeskPalette::TEXT_MUTED);
            let empty_now = manual_addr.text().is_empty();
            BasicTextFieldDecorated(
                manual_addr.clone(),
                Modifier::empty()
                    .weight(1.0)
                    .background(DeskPalette::WELL_BG)
                    .border(
                        1.0,
                        DeskPalette::BORDER_SUBTLE,
                        RoundedCornerShape::uniform(10.0),
                    )
                    .rounded_corners(10.0)
                    .padding_symmetric(11.0, 9.0),
                BasicTextFieldOptions {
                    text_style: text_style(13.0, DeskPalette::TEXT_PRIMARY, false),
                    line_limits: TextFieldLineLimits::SingleLine,
                    keyboard_options: KeyboardOptions {
                        keyboard_type: KeyboardType::Uri,
                        capitalization: KeyboardCapitalization::None,
                        auto_correct: false,
                        ime_action: ImeAction::Go,
                        content_type: None,
                    },
                    on_keyboard_action: Some(submit_action.clone()),
                    ..BasicTextFieldOptions::default()
                },
                move |scope| {
                    Box(
                        Modifier::empty().fill_max_width(),
                        BoxSpec::new().content_alignment(Alignment::CENTER_START),
                        move || {
                            if empty_now {
                                Text(
                                    if compact {
                                        "IP, Tailscale, or host:port..."
                                    } else {
                                        "Connect directly via LAN IP, Tailscale IP, or host:port..."
                                    },
                                    Modifier::empty(),
                                    text_style(12.5, DeskPalette::TEXT_MUTED, false),
                                );
                            }
                            let _ = scope.inner_text_field();
                        },
                    );
                },
            );
            Box(
                Modifier::empty()
                    .background(DeskPalette::ACCENT)
                    .border(
                        1.0,
                        Color::rgba(1.0, 1.0, 1.0, 0.22),
                        RoundedCornerShape::uniform(10.0),
                    )
                    .rounded_corners(10.0)
                    .padding_symmetric(if compact { 14.0 } else { 18.0 }, 9.0)
                    .clickable({
                        let h = host.clone();
                        let st = manual_addr.clone();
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
                        text_style(12.5, Color::WHITE, true),
                    );
                },
            );
        },
    );
}

#[composable]
fn StatusPill(line: String) {
    let is_warn = line.contains("Waiting for approval")
        || line.contains("failed")
        || line.contains("Cannot connect")
        || line.contains("not installed")
        || line.contains("did not");
    let dot_col = if is_warn {
        DeskPalette::AMBER
    } else {
        DeskPalette::CYAN
    };
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(if is_warn {
                DeskPalette::AMBER_SOFT
            } else {
                DeskPalette::WELL_BG
            })
            .border(
                1.0,
                if is_warn {
                    DeskPalette::AMBER_BORDER
                } else {
                    DeskPalette::BORDER_SUBTLE
                },
                RoundedCornerShape::uniform(11.0),
            )
            .rounded_corners(11.0)
            .padding_symmetric(12.0, 8.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            StatusDot(7.0, dot_col);
            Text(
                line.clone(),
                Modifier::empty().weight(1.0),
                text_style(
                    12.0,
                    if is_warn {
                        DeskPalette::AMBER
                    } else {
                        DeskPalette::TEXT_SECONDARY
                    },
                    is_warn,
                ),
            );
        },
    );
}

#[composable]
fn EmptyPeersCard(host: DeskHostHandle) {
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(DeskPalette::CARD_OFFLINE_BG)
            .border(
                1.0,
                DeskPalette::BORDER_SUBTLE,
                RoundedCornerShape::uniform(14.0),
            )
            .rounded_corners(14.0)
            .padding_symmetric(16.0, 18.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(12.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            LeadingIconBadge(
                icons::MONITOR,
                DeskPalette::SURFACE_PILL,
                DeskPalette::BORDER_SUBTLE,
                DeskPalette::TEXT_MUTED,
                None,
            );
            Column(
                Modifier::empty().weight(1.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                || {
                    Text(
                        "No online hosts discovered yet",
                        Modifier::empty(),
                        text_style(13.5, DeskPalette::TEXT_PRIMARY, true),
                    );
                    Text(
                        "Tap Scan to wake LAN / Tailscale devices, or enter an address above.",
                        Modifier::empty(),
                        text_style(11.5, DeskPalette::TEXT_MUTED, false),
                    );
                },
            );
            let h_scan = host.clone();
            Box(
                Modifier::empty()
                    .background(DeskPalette::SURFACE_PILL)
                    .border(
                        1.0,
                        DeskPalette::BORDER_CARD,
                        RoundedCornerShape::uniform(10.0),
                    )
                    .rounded_corners(10.0)
                    .padding_symmetric(12.0, 7.0)
                    .clickable(move |_pt| h_scan.0.on_refresh_peers()),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "Scan",
                        Modifier::empty(),
                        text_style(12.0, DeskPalette::TEXT_PRIMARY, true),
                    );
                },
            );
        },
    );
}

#[composable]
fn AndroidControlCard(host: DeskHostHandle, a11y_ready: bool) {
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(if a11y_ready {
                DeskPalette::GREEN_SOFT
            } else {
                DeskPalette::AMBER_SOFT
            })
            .border(
                1.0,
                if a11y_ready {
                    DeskPalette::GREEN_BORDER
                } else {
                    DeskPalette::AMBER_BORDER
                },
                RoundedCornerShape::uniform(14.0),
            )
            .rounded_corners(14.0)
            .padding(13.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(11.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            LeadingIconBadge(
                icons::SHIELD,
                if a11y_ready {
                    Color::rgba(0.14, 0.42, 0.26, 0.65)
                } else {
                    Color::rgba(0.42, 0.30, 0.08, 0.65)
                },
                if a11y_ready {
                    DeskPalette::GREEN_BORDER
                } else {
                    DeskPalette::AMBER_BORDER
                },
                if a11y_ready {
                    DeskPalette::GREEN
                } else {
                    DeskPalette::AMBER
                },
                None,
            );
            Column(
                Modifier::empty().weight(1.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                move || {
                    Text(
                        if a11y_ready {
                            "Remote Input Ready"
                        } else {
                            "Remote Input Disabled (View-Only)"
                        },
                        Modifier::empty(),
                        text_style(
                            13.0,
                            if a11y_ready {
                                DeskPalette::GREEN
                            } else {
                                DeskPalette::AMBER
                            },
                            true,
                        ),
                    );
                    Text(
                        if a11y_ready {
                            "CranDesk Accessibility Service is active — viewers can tap, drag, scroll, and type."
                        } else {
                            "Enable CranDesk Remote Control in Accessibility Settings to allow touch & keyboard input."
                        },
                        Modifier::empty(),
                        text_style(11.0, DeskPalette::TEXT_SECONDARY, false),
                    );
                },
            );
            let h_a11y = host.clone();
            Box(
                Modifier::empty()
                    .background(if a11y_ready {
                        DeskPalette::SURFACE_PILL
                    } else {
                        DeskPalette::AMBER
                    })
                    .border(
                        1.0,
                        if a11y_ready {
                            DeskPalette::BORDER_CARD
                        } else {
                            DeskPalette::AMBER
                        },
                        RoundedCornerShape::uniform(10.0),
                    )
                    .rounded_corners(10.0)
                    .padding_symmetric(12.0, 7.0)
                    .clickable(move |_pt| h_a11y.0.on_open_android_control_settings()),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                move || {
                    Text(
                        if a11y_ready {
                            "Settings"
                        } else {
                            "Enable"
                        },
                        Modifier::empty(),
                        text_style(
                            12.0,
                            if a11y_ready {
                                DeskPalette::TEXT_PRIMARY
                            } else {
                                Color::rgba(0.06, 0.06, 0.08, 1.0)
                            },
                            true,
                        ),
                    );
                },
            );
        },
    );
}

#[composable]
fn AndroidBtHidCard(host: DeskHostHandle, bt_active: bool) {
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(if bt_active {
                DeskPalette::GREEN_SOFT
            } else {
                DeskPalette::CARD_BG
            })
            .border(
                1.0,
                if bt_active {
                    DeskPalette::GREEN_BORDER
                } else {
                    DeskPalette::BORDER_CARD
                },
                RoundedCornerShape::uniform(14.0),
            )
            .rounded_corners(14.0)
            .padding(13.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(11.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            LeadingIconBadge(
                icons::BLUETOOTH,
                if bt_active {
                    Color::rgba(0.14, 0.42, 0.26, 0.65)
                } else {
                    DeskPalette::ACCENT_SOFT
                },
                if bt_active {
                    DeskPalette::GREEN_BORDER
                } else {
                    DeskPalette::ACCENT_BORDER
                },
                if bt_active {
                    DeskPalette::GREEN
                } else {
                    DeskPalette::CYAN
                },
                None,
            );
            Column(
                Modifier::empty().weight(1.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                move || {
                    Text(
                        if bt_active {
                            "iOS Bluetooth HID Bridge Active"
                        } else {
                            "iOS Bluetooth HID Bridge"
                        },
                        Modifier::empty(),
                        text_style(
                            13.0,
                            if bt_active {
                                DeskPalette::GREEN
                            } else {
                                DeskPalette::TEXT_PRIMARY
                            },
                            true,
                        ),
                    );
                    Text(
                        if bt_active {
                            "Listening on UDP :9971 — pair in iPhone Bluetooth Settings & enable AssistiveTouch."
                        } else {
                            "Relay desktop mouse & keyboard to iPhone over Bluetooth HID with zero root or dongle."
                        },
                        Modifier::empty(),
                        text_style(11.0, DeskPalette::TEXT_SECONDARY, false),
                    );
                },
            );
            let h_bt = host.clone();
            Box(
                Modifier::empty()
                    .background(if bt_active {
                        DeskPalette::RED_SOFT
                    } else {
                        DeskPalette::ACCENT
                    })
                    .border(
                        1.0,
                        if bt_active {
                            DeskPalette::RED_BORDER
                        } else {
                            Color::rgba(1.0, 1.0, 1.0, 0.22)
                        },
                        RoundedCornerShape::uniform(10.0),
                    )
                    .rounded_corners(10.0)
                    .padding_symmetric(12.0, 7.0)
                    .clickable(move |_pt| h_bt.0.on_toggle_android_bt_hid()),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                move || {
                    Text(
                        if bt_active { "Stop" } else { "Start" },
                        Modifier::empty(),
                        text_style(12.0, Color::WHITE, true),
                    );
                },
            );
        },
    );
}

#[composable]
fn IosBtHidCard(host: DeskHostHandle, bridge_addr: Option<String>) {
    let ready = bridge_addr.is_some();
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(if ready {
                DeskPalette::GREEN_SOFT
            } else {
                DeskPalette::CARD_BG
            })
            .border(
                1.0,
                if ready {
                    DeskPalette::GREEN_BORDER
                } else {
                    DeskPalette::BORDER_CARD
                },
                RoundedCornerShape::uniform(14.0),
            )
            .rounded_corners(14.0)
            .padding(13.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(11.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            LeadingIconBadge(
                icons::BLUETOOTH,
                if ready {
                    Color::rgba(0.14, 0.42, 0.26, 0.65)
                } else {
                    DeskPalette::SURFACE_PILL
                },
                if ready {
                    DeskPalette::GREEN_BORDER
                } else {
                    DeskPalette::BORDER_CARD
                },
                if ready {
                    DeskPalette::GREEN
                } else {
                    DeskPalette::TEXT_SECONDARY
                },
                None,
            );
            Column(
                Modifier::empty().weight(1.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                {
                    let bridge_addr = bridge_addr.clone();
                    move || {
                        Text(
                            if ready {
                                "iOS Remote Control Ready (BT HID)"
                            } else {
                                "iOS Remote Control (Bluetooth HID)"
                            },
                            Modifier::empty(),
                            text_style(
                                13.0,
                                if ready {
                                    DeskPalette::GREEN
                                } else {
                                    DeskPalette::TEXT_PRIMARY
                                },
                                true,
                            ),
                        );
                        let desc = match bridge_addr.as_deref() {
                            Some(addr) => format!(
                                "Bridge at {addr}. Ensure Bluetooth is paired & AssistiveTouch is ON."
                            ),
                            None => "Screen share works now. For mouse/keyboard input, start BT HID on an Android device on this Wi-Fi (or crandesk-bt-hid on Linux).".to_owned(),
                        };
                        Text(
                            desc,
                            Modifier::empty(),
                            text_style(11.0, DeskPalette::TEXT_SECONDARY, false),
                        );
                    }
                },
            );
            let h_probe = host.clone();
            Box(
                Modifier::empty()
                    .background(DeskPalette::SURFACE_PILL)
                    .border(
                        1.0,
                        DeskPalette::BORDER_CARD,
                        RoundedCornerShape::uniform(10.0),
                    )
                    .rounded_corners(10.0)
                    .padding_symmetric(10.0, 7.0)
                    .clickable(move |_pt| h_probe.0.on_refresh_peers()),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "Probe",
                        Modifier::empty(),
                        text_style(12.0, DeskPalette::TEXT_PRIMARY, false),
                    );
                },
            );
        },
    );
}

#[composable]
fn PeerRowCard(host: DeskHostHandle, peer: PeerCard) {
    let ep_click = peer.endpoint.clone();
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(if peer.online {
                DeskPalette::CARD_BG
            } else {
                DeskPalette::CARD_OFFLINE_BG
            })
            .border(
                1.0,
                if peer.online {
                    DeskPalette::BORDER_CARD
                } else {
                    DeskPalette::BORDER_SUBTLE
                },
                RoundedCornerShape::uniform(14.0),
            )
            .rounded_corners(14.0)
            .padding_symmetric(13.0, 11.0)
            .clickable(move |_pt| host.0.on_connect(ep_click.clone())),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(11.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            LeadingIconBadge(
                icons::MONITOR,
                if peer.online {
                    DeskPalette::SURFACE_PILL
                } else {
                    DeskPalette::WELL_BG
                },
                if peer.online {
                    DeskPalette::BORDER_CARD
                } else {
                    DeskPalette::BORDER_SUBTLE
                },
                if peer.online {
                    DeskPalette::TEXT_PRIMARY
                } else {
                    DeskPalette::TEXT_MUTED
                },
                Some(if peer.online {
                    DeskPalette::GREEN
                } else {
                    DeskPalette::TEXT_MUTED
                }),
            );
            Column(
                Modifier::empty().weight(1.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                {
                    let p = peer.clone();
                    move || {
                        Row(
                            Modifier::empty(),
                            RowSpec::new()
                                .horizontal_arrangement(LinearArrangement::spaced_by(6.0))
                                .vertical_alignment(VerticalAlignment::CenterVertically),
                            {
                                let p = p.clone();
                                move || {
                                    Text(
                                        p.name.clone(),
                                        Modifier::empty(),
                                        text_style(
                                            14.5,
                                            if p.online {
                                                DeskPalette::TEXT_PRIMARY
                                            } else {
                                                DeskPalette::TEXT_SECONDARY
                                            },
                                            true,
                                        ),
                                    );
                                    if p.trusted {
                                        Glyph(icons::SHIELD, 12.0, DeskPalette::GREEN);
                                    }
                                }
                            },
                        );
                        Text(
                            p.endpoint.clone(),
                            Modifier::empty(),
                            text_style(11.5, DeskPalette::TEXT_MUTED, false),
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
                            let (badge_bg, badge_fg, badge_bd) = match kind {
                                PathKind::Thunderbolt | PathKind::Lan => (
                                    DeskPalette::GREEN_SOFT,
                                    DeskPalette::GREEN,
                                    DeskPalette::GREEN_BORDER,
                                ),
                                PathKind::Wifi => (
                                    DeskPalette::CYAN_SOFT,
                                    DeskPalette::CYAN,
                                    DeskPalette::CYAN_BORDER,
                                ),
                                PathKind::Tailscale => (
                                    DeskPalette::PURPLE_SOFT,
                                    DeskPalette::PURPLE,
                                    DeskPalette::PURPLE_BORDER,
                                ),
                                PathKind::Other => (
                                    DeskPalette::SURFACE_PILL,
                                    DeskPalette::TEXT_SECONDARY,
                                    DeskPalette::BORDER_CARD,
                                ),
                            };
                            Box(
                                Modifier::empty()
                                    .background(badge_bg)
                                    .border(1.0, badge_bd, RoundedCornerShape::uniform(8.0))
                                    .rounded_corners(8.0)
                                    .padding_symmetric(8.0, 3.0),
                                BoxSpec::new().content_alignment(Alignment::CENTER),
                                move || {
                                    Text(
                                        kind.label(),
                                        Modifier::empty(),
                                        text_style(10.5, badge_fg, true),
                                    );
                                },
                            );
                        }
                        if let Some(rtt) = p.rtt_ms {
                            let col = if rtt < 2.0 {
                                DeskPalette::GREEN
                            } else if rtt < 10.0 {
                                DeskPalette::CYAN
                            } else {
                                DeskPalette::AMBER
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
                                text_style(11.0, DeskPalette::TEXT_MUTED, false),
                            );
                        }
                        Glyph(icons::CHEVRON_RIGHT, 16.0, DeskPalette::TEXT_MUTED);
                    }
                },
            );
        },
    );
}

#[composable]
fn UsbAndroidRowCard(host: DeskHostHandle, dev: crate::UsbAndroidCard) {
    let serial_click = dev.serial.clone();
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(DeskPalette::CARD_BG)
            .border(1.0, DeskPalette::BORDER_CARD, RoundedCornerShape::uniform(14.0))
            .rounded_corners(14.0)
            .padding_symmetric(13.0, 11.0)
            .clickable(move |_pt| host.0.on_connect_usb_android(serial_click.clone())),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(11.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            LeadingIconBadge(
                icons::PHONE,
                DeskPalette::CYAN_SOFT,
                DeskPalette::CYAN_BORDER,
                DeskPalette::CYAN,
                Some(DeskPalette::CYAN),
            );
            Column(
                Modifier::empty().weight(1.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                {
                    let d = dev.clone();
                    move || {
                        Text(
                            d.model.clone(),
                            Modifier::empty(),
                            text_style(14.0, DeskPalette::TEXT_PRIMARY, true),
                        );
                        Text(
                            d.serial.clone(),
                            Modifier::empty(),
                            text_style(11.0, DeskPalette::TEXT_MUTED, false),
                        );
                    }
                },
            );
            Row(
                Modifier::empty()
                    .background(DeskPalette::CYAN_SOFT)
                    .border(
                        1.0,
                        DeskPalette::CYAN_BORDER,
                        RoundedCornerShape::uniform(8.0),
                    )
                    .rounded_corners(8.0)
                    .padding_symmetric(7.0, 3.5),
                RowSpec::new()
                    .horizontal_arrangement(LinearArrangement::spaced_by(3.0))
                    .vertical_alignment(VerticalAlignment::CenterVertically),
                {
                    let tr = dev.transport.clone();
                    move || {
                        Glyph(icons::USB, 12.0, DeskPalette::CYAN);
                        Text(tr.clone(), Modifier::empty(), text_style(10.5, DeskPalette::CYAN, true));
                    }
                },
            );
            Box(
                Modifier::empty()
                    .background(DeskPalette::ACCENT)
                    .rounded_corners(9.0)
                    .padding_symmetric(12.0, 7.0),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "Control",
                        Modifier::empty(),
                        text_style(12.0, Color::WHITE, true),
                    );
                },
            );
        },
    );
}

#[composable]
fn TrustedPeerRowCard(host: DeskHostHandle, tp: crate::TrustedPeerUi, compact: bool) {
    let allowed = tp.allow_control;
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(DeskPalette::CARD_BG)
            .border(1.0, DeskPalette::BORDER_CARD, RoundedCornerShape::uniform(14.0))
            .rounded_corners(14.0)
            .padding_symmetric(13.0, 11.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            LeadingIconBadge(
                icons::SHIELD,
                if allowed {
                    DeskPalette::GREEN_SOFT
                } else {
                    DeskPalette::SURFACE_PILL
                },
                if allowed {
                    DeskPalette::GREEN_BORDER
                } else {
                    DeskPalette::BORDER_CARD
                },
                if allowed {
                    DeskPalette::GREEN
                } else {
                    DeskPalette::TEXT_SECONDARY
                },
                None,
            );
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
                            text_style(14.0, DeskPalette::TEXT_PRIMARY, true),
                        );
                        let sub = if p.last_addr.is_empty() {
                            "paired peer".to_owned()
                        } else {
                            p.last_addr.clone()
                        };
                        Text(
                            sub,
                            Modifier::empty(),
                            text_style(11.0, DeskPalette::TEXT_MUTED, false),
                        );
                    }
                },
            );
            let h_tog = host.clone();
            let pk_tog = tp.pubkey_hex.clone();
            Box(
                Modifier::empty()
                    .background(if allowed {
                        DeskPalette::GREEN_SOFT
                    } else {
                        DeskPalette::SURFACE_PILL
                    })
                    .border(
                        1.0,
                        if allowed {
                            DeskPalette::GREEN_BORDER
                        } else {
                            DeskPalette::BORDER_CARD
                        },
                        RoundedCornerShape::uniform(9.0),
                    )
                    .rounded_corners(9.0)
                    .padding_symmetric(if compact { 9.0 } else { 11.0 }, 6.5)
                    .clickable(move |_pt| h_tog.0.on_set_peer_control(pk_tog.clone(), !allowed)),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                move || {
                    Text(
                        if allowed {
                            if compact {
                                "Control"
                            } else {
                                "Full Control"
                            }
                        } else {
                            "View Only"
                        },
                        Modifier::empty(),
                        text_style(
                            11.5,
                            if allowed {
                                DeskPalette::GREEN
                            } else {
                                DeskPalette::TEXT_SECONDARY
                            },
                            true,
                        ),
                    );
                },
            );
            let h_rev = host.clone();
            let pk_rev = tp.pubkey_hex.clone();
            HudCircleButton(
                icons::TRASH,
                30.0,
                DeskPalette::RED_SOFT,
                DeskPalette::RED_BORDER,
                DeskPalette::RED,
                move || h_rev.0.on_revoke_peer(pk_rev.clone()),
            );
        },
    );
}

#[composable]
pub(crate) fn ApprovalBanner(host: DeskHostHandle, req: PendingApprovalUi, compact: bool) {
    let glass = hud_dock_glass(LiquidShape::RoundedRect(16.0))
        .tint(Color::rgba(0.08, 0.14, 0.26, 0.78));
    GlassSurface(
        Modifier::empty().fill_max_width(),
        glass,
        move || {
            let host = host.clone();
            let req = req.clone();
            if compact {
                Column(
                    Modifier::empty()
                        .fill_max_width()
                        .border(
                            1.0,
                            DeskPalette::ACCENT_BORDER,
                            RoundedCornerShape::uniform(16.0),
                        )
                        .rounded_corners(16.0)
                        .padding(14.0),
                    ColumnSpec::new()
                        .vertical_arrangement(LinearArrangement::spaced_by(10.0))
                        .horizontal_alignment(HorizontalAlignment::Start),
                    move || {
                        ApprovalIdentityRow(req.clone());
                        ApprovalButtonsRow(host.clone(), req.id.clone());
                    },
                );
            } else {
                Row(
                    Modifier::empty()
                        .fill_max_width()
                        .border(
                            1.0,
                            DeskPalette::ACCENT_BORDER,
                            RoundedCornerShape::uniform(16.0),
                        )
                        .rounded_corners(16.0)
                        .padding(14.0),
                    RowSpec::new()
                        .horizontal_arrangement(LinearArrangement::spaced_by(12.0))
                        .vertical_alignment(VerticalAlignment::CenterVertically),
                    move || {
                        Box(
                            Modifier::empty().weight(1.0),
                            BoxSpec::new().content_alignment(Alignment::CENTER_START),
                            {
                                let req = req.clone();
                                move || ApprovalIdentityRow(req.clone())
                            },
                        );
                        ApprovalButtonsRow(host.clone(), req.id.clone());
                    },
                );
            }
        },
    );
}

#[composable]
fn ApprovalIdentityRow(req: PendingApprovalUi) {
    Row(
        Modifier::empty(),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            LeadingIconBadge(
                icons::SHIELD,
                DeskPalette::ACCENT_SOFT,
                DeskPalette::ACCENT_BORDER,
                DeskPalette::CYAN,
                None,
            );
            let req_name = req.name.clone();
            let req_addr = req.peer_addr.clone();
            let req_code = req.code_display.clone();
            Column(
                Modifier::empty(),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(3.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                move || {
                    Text(
                        format!("Approve connection from {req_name}?"),
                        Modifier::empty(),
                        text_style(13.5, Color::WHITE, true),
                    );
                    Text(
                        format!("{req_addr}  ·  Code {req_code}"),
                        Modifier::empty(),
                        text_style(11.5, DeskPalette::TEXT_SECONDARY, false),
                    );
                },
            );
        },
    );
}

#[composable]
fn ApprovalButtonsRow(host: DeskHostHandle, id: String) {
    Row(
        Modifier::empty(),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(7.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            let h1 = host.clone();
            let id1 = id.clone();
            Box(
                Modifier::empty()
                    .background(DeskPalette::GREEN)
                    .rounded_corners(9.0)
                    .padding_symmetric(11.0, 7.0)
                    .clickable(move |_pt| h1.0.on_approve_peer(id1.clone(), true)),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "Allow + Control",
                        Modifier::empty(),
                        text_style(11.5, Color::rgba(0.03, 0.08, 0.05, 1.0), true),
                    );
                },
            );
            let h2 = host.clone();
            let id2 = id.clone();
            Box(
                Modifier::empty()
                    .background(DeskPalette::ACCENT)
                    .rounded_corners(9.0)
                    .padding_symmetric(10.0, 7.0)
                    .clickable(move |_pt| h2.0.on_approve_peer(id2.clone(), false)),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "View Only",
                        Modifier::empty(),
                        text_style(11.5, Color::WHITE, true),
                    );
                },
            );
            let h3 = host.clone();
            let id3 = id.clone();
            Box(
                Modifier::empty()
                    .background(DeskPalette::RED_SOFT)
                    .border(
                        1.0,
                        DeskPalette::RED_BORDER,
                        RoundedCornerShape::uniform(9.0),
                    )
                    .rounded_corners(9.0)
                    .padding_symmetric(10.0, 7.0)
                    .clickable(move |_pt| h3.0.on_deny_peer(id3.clone())),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "Deny",
                        Modifier::empty(),
                        text_style(11.5, DeskPalette::RED, true),
                    );
                },
            );
        },
    );
}
