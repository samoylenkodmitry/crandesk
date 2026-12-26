//! Floating Liquid Glass viewer controls:
//! - Desktop: sleek top-center floating glass dock with expandable Codec/Tools/Nav drawer,
//!   hideable down to an unobtrusive top-center translucent glass peek pill.
//! - Mobile: collapsible into a single floating movable Liquid Glass circle (orb) that drags
//!   1:1 under the finger, edge-snaps smoothly on release, stays above the software keyboard,
//!   expands on tap into a Liquid Glass control panel, and can also tuck into a screen-edge tab.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use cranpose::liquid::prelude::*;
use cranpose::prelude::*;
use cranpose_core::{LaunchedEffect, MutableState, delay, remember, rememberMutableStateOf};
use cranpose_ui::{
    Alignment, BasicTextFieldWithOptions, BoxSpec, Color, ColumnSpec, FocusRequester,
    GraphicsLayer, HorizontalAlignment, ImeAction, Indication, KeyboardActionHandler,
    KeyboardCapitalization, KeyboardOptions, KeyboardType, LinearArrangement, Modifier,
    PointerEventKind, RoundedCornerShape, RowSpec, Size, TextFieldLineLimits, TextFieldState,
    VerticalAlignment, clipboard_session::ClipboardManager,
};
use crandesk_proto::message::{CodecMode, InputAction, Key as DeskKey, MouseButton, PathKind, mods};

use crate::icons::{self, Glyph};
use crate::theme::{
    DeskPalette, HudChip, HudCircleButton, StatusDot, control_orb_glass, hud_dock_glass,
    latency_color, peek_handle_glass, text_style,
};
use crate::{
    DeskHostHandle, DeskUiState, ViewerTool, commit_visible_region_to_host, sanitize_region,
    sync_cursor_to_zoom_center, zoom_region_fill,
};

/// Diameter of the mobile floating movable control glass circle in dp.
pub const MOBILE_ORB_DIAMETER: f32 = 52.0;
const ORB_EDGE_MARGIN: f32 = 10.0;
const ORB_DRAG_SLOP_DP: f32 = 7.0;

/// Visibility state of the viewer's floating controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudMode {
    /// Expanded floating Liquid Glass dock (desktop) or floating control panel (mobile).
    Expanded,
    /// Mobile collapsed state: a single floating movable Liquid Glass control circle.
    Orb,
    /// Fully hidden into a minimal translucent screen-edge peek handle.
    Hidden,
}

/// Persisted logical anchor for the mobile movable floating glass circle so rotation and
/// software-keyboard resizing keep it on the user's chosen side and relative vertical band.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OrbAnchor {
    pub dock_right: bool,
    pub y_frac: f32,
}

impl Default for OrbAnchor {
    fn default() -> Self {
        Self {
            dock_right: true,
            y_frac: 0.62,
        }
    }
}

/// Returns whether the viewer should use the mobile floating-orb layout.
pub fn is_mobile_hud_layout(
    is_ios: bool,
    has_android_control: bool,
    viewport_w: f32,
    viewport_h: f32,
) -> bool {
    cfg!(any(target_os = "ios", target_os = "android"))
        || is_ios
        || has_android_control
        || (viewport_w > 1.0
            && viewport_h > 1.0
            && viewport_w < 600.0
            && viewport_h > viewport_w * 1.15)
}

/// Clamps the floating glass circle's top-left `(x, y)` cleanly inside the visible above-keyboard
/// viewport bounds and below `safe_top`.
pub fn clamp_orb_position(
    x: f32,
    y: f32,
    viewport_w: f32,
    viewport_h: f32,
    safe_top: f32,
    bottom_inset: f32,
    diameter: f32,
) -> (f32, f32) {
    let min_x = ORB_EDGE_MARGIN;
    let max_x = (viewport_w - diameter - ORB_EDGE_MARGIN).max(min_x);
    let min_y = safe_top + ORB_EDGE_MARGIN;
    let max_y = (viewport_h - diameter - bottom_inset - ORB_EDGE_MARGIN).max(min_y);
    (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
}

/// Resolves an [`OrbAnchor`] into concrete top-left `(x, y)` coordinates for the current viewport.
pub fn resolve_orb_position_for_viewport(
    anchor: OrbAnchor,
    viewport_w: f32,
    viewport_h: f32,
    safe_top: f32,
    bottom_inset: f32,
    diameter: f32,
) -> (f32, f32) {
    let min_x = ORB_EDGE_MARGIN;
    let max_x = (viewport_w - diameter - ORB_EDGE_MARGIN).max(min_x);
    let min_y = safe_top + ORB_EDGE_MARGIN;
    let max_y = (viewport_h - diameter - bottom_inset - ORB_EDGE_MARGIN).max(min_y);
    let x = if anchor.dock_right { max_x } else { min_x };
    let y = min_y + (max_y - min_y) * anchor.y_frac.clamp(0.0, 1.0);
    (x, y)
}

/// Snaps a dragged orb to the nearest horizontal screen edge while keeping its exact vertical
/// position, returning `(snapped_x, snapped_y, updated_anchor)`.
pub fn snap_orb_to_edge(
    x: f32,
    y: f32,
    viewport_w: f32,
    viewport_h: f32,
    safe_top: f32,
    bottom_inset: f32,
    diameter: f32,
) -> (f32, f32, OrbAnchor) {
    let (cx, cy) = clamp_orb_position(x, y, viewport_w, viewport_h, safe_top, bottom_inset, diameter);
    let center_x = cx + diameter * 0.5;
    let dock_right = center_x >= viewport_w * 0.5;
    let min_x = ORB_EDGE_MARGIN;
    let max_x = (viewport_w - diameter - ORB_EDGE_MARGIN).max(min_x);
    let min_y = safe_top + ORB_EDGE_MARGIN;
    let max_y = (viewport_h - diameter - bottom_inset - ORB_EDGE_MARGIN).max(min_y);
    let span_y = (max_y - min_y).max(1.0);
    let y_frac = ((cy - min_y) / span_y).clamp(0.0, 1.0);
    let snapped_x = if dock_right { max_x } else { min_x };
    (snapped_x, cy, OrbAnchor { dock_right, y_frac })
}

/// Computes the `(x, y)` origin for the expanded mobile Liquid Glass control panel so it opens
/// near the orb's vertical band while staying completely inside the visible viewport.
pub fn compute_mobile_panel_origin(
    orb_y: f32,
    viewport_w: f32,
    viewport_h: f32,
    safe_top: f32,
    bottom_inset: f32,
    panel_w: f32,
    panel_h: f32,
) -> (f32, f32) {
    let x = ((viewport_w - panel_w) * 0.5).max(8.0);
    let min_y = safe_top + 10.0;
    let max_y = (viewport_h - panel_h - bottom_inset - 10.0).max(min_y);
    let desired_y = orb_y + MOBILE_ORB_DIAMETER * 0.5 - panel_h * 0.5;
    (x, desired_y.clamp(min_y, max_y))
}

/// Top clearance in dp reserved above the remote desktop when auto-panning to reach the host
/// menu bar (shrinks automatically when floating controls are collapsed or hidden).
pub fn compute_hud_top_clearance(
    is_mobile: bool,
    mode: HudMode,
    more_open: bool,
    kbd_open: bool,
    safe_top: f32,
) -> f32 {
    let base = safe_top + 10.0;
    if is_mobile {
        match mode {
            HudMode::Orb | HudMode::Hidden => base + 8.0,
            HudMode::Expanded => base + 220.0,
        }
    } else {
        match mode {
            HudMode::Hidden => base + 14.0,
            HudMode::Orb => base + 14.0,
            HudMode::Expanded => {
                base + 48.0 + if more_open { 44.0 } else { 0.0 } + if kbd_open { 44.0 } else { 0.0 }
            }
        }
    }
}

/// Shared handles passed into desktop & mobile viewer HUD components.
#[derive(Clone)]
pub(crate) struct ViewerHudContext {
    pub host: DeskHostHandle,
    pub state: DeskUiState,
    pub hud_mode: MutableState<HudMode>,
    pub more_open: MutableState<bool>,
    pub region_cell: Rc<Cell<(f32, f32, f32, f32)>>,
    pub preview_region: MutableState<Option<(f32, f32, f32, f32)>>,
    pub preview_fallback_gen: MutableState<u64>,
    pub view_size: Rc<Cell<(f32, f32)>>,
    pub disp_size_cell: Rc<Cell<(f32, f32)>>,
    pub density_cell: Rc<Cell<f32>>,
    pub cursor_cell: Rc<Cell<(f32, f32)>>,
    pub tool: MutableState<ViewerTool>,
    pub kbd_open: MutableState<bool>,
    pub kbd_state: TextFieldState,
    pub kbd_focus: FocusRequester,
    pub kbd_action: KeyboardActionHandler,
    pub viewer_focus: FocusRequester,
    pub canvas_w: f32,
    pub canvas_h: f32,
    pub safe_top: f32,
    pub safe_bottom: f32,
    pub zoom_factor: f32,
    pub is_overscrolled: bool,
    pub active_tool: ViewerTool,
    pub kbd_is_open: bool,
}

impl PartialEq for ViewerHudContext {
    fn eq(&self, other: &Self) -> bool {
        self.host == other.host
            && self.state == other.state
            && self.hud_mode == other.hud_mode
            && self.more_open == other.more_open
            && Rc::ptr_eq(&self.region_cell, &other.region_cell)
            && self.preview_region == other.preview_region
            && self.preview_fallback_gen == other.preview_fallback_gen
            && Rc::ptr_eq(&self.view_size, &other.view_size)
            && Rc::ptr_eq(&self.disp_size_cell, &other.disp_size_cell)
            && Rc::ptr_eq(&self.density_cell, &other.density_cell)
            && Rc::ptr_eq(&self.cursor_cell, &other.cursor_cell)
            && self.tool == other.tool
            && self.kbd_open == other.kbd_open
            && self.canvas_w == other.canvas_w
            && self.canvas_h == other.canvas_h
            && self.safe_top == other.safe_top
            && self.safe_bottom == other.safe_bottom
            && self.zoom_factor == other.zoom_factor
            && self.is_overscrolled == other.is_overscrolled
            && self.active_tool == other.active_tool
            && self.kbd_is_open == other.kbd_is_open
    }
}

impl ViewerHudContext {
    fn zoom_by(&self, factor: f32) {
        let reg = self.region_cell.get();
        let (vw, vh) = self.view_size.get();
        let (dw, dh) = self.disp_size_cell.get();
        let (cx, cy) = self.cursor_cell.get();
        let ax = ((cx - reg.0) / reg.2.max(0.01)).clamp(0.1, 0.9);
        let ay = ((cy - reg.1) / reg.3.max(0.01)).clamp(0.1, 0.9);
        let next = zoom_region_fill(reg, ax, ay, factor, dw / dh.max(1.0), vw / vh.max(1.0));
        self.region_cell.set(next);
        self.preview_region.set(Some(next));
        sync_cursor_to_zoom_center(&self.host, &self.cursor_cell, next);
        let _ = commit_visible_region_to_host(
            &self.host,
            vw,
            vh,
            dw,
            dh,
            next,
            self.density_cell.get(),
        );
        self.preview_fallback_gen
            .set(self.preview_fallback_gen.get().wrapping_add(1));
    }

    fn toggle_fill_or_reset(&self) {
        let reg = self.region_cell.get();
        let zoomed_or_shifted =
            reg.2 < 0.99 || reg.3 < 0.99 || reg.0.abs() > 0.005 || reg.1.abs() > 0.005;
        let (vw, vh) = self.view_size.get();
        let (dw, dh) = self.disp_size_cell.get();
        let disp_a = dw / dh.max(1.0);
        let view_a = vw / vh.max(1.0);
        let next = if !zoomed_or_shifted && view_a < disp_a * 0.85 {
            let (cx, cy) = self.cursor_cell.get();
            let nw = (view_a / disp_a).clamp(0.08, 1.0);
            sanitize_region(cx - nw * 0.5, cy - 0.5, nw, 1.0)
        } else {
            (0.0, 0.0, 1.0, 1.0)
        };
        self.region_cell.set(next);
        self.preview_region.set(Some(next));
        sync_cursor_to_zoom_center(&self.host, &self.cursor_cell, next);
        let _ = commit_visible_region_to_host(
            &self.host,
            vw,
            vh,
            dw,
            dh,
            next,
            self.density_cell.get(),
        );
        self.preview_fallback_gen
            .set(self.preview_fallback_gen.get().wrapping_add(1));
        self.tool.set(ViewerTool::Pointer);
    }

    fn zoom_pill_label(&self) -> String {
        let (vw, vh) = self.view_size.get();
        let (dw, dh) = self.disp_size_cell.get();
        if self.zoom_factor > 1.02 {
            format!("{:.1}x", self.zoom_factor)
        } else if self.is_overscrolled {
            "Reset".to_owned()
        } else if (vw / vh.max(1.0)) < (dw / dh.max(1.0)) * 0.85 {
            "Fill".to_owned()
        } else {
            "1.0x".to_owned()
        }
    }

    fn fire_mouse_click(&self, btn: MouseButton) {
        let (rx, ry) = self.cursor_cell.get();
        self.host.0.on_input(InputAction::PointerButton {
            button: btn,
            pressed: true,
            x: rx,
            y: ry,
        });
        self.host.0.on_input(InputAction::PointerButton {
            button: btn,
            pressed: false,
            x: rx,
            y: ry,
        });
    }

    fn paste_clipboard(&self) {
        let txt = ClipboardManager.text().unwrap_or_default();
        self.host.0.on_paste_clipboard(txt);
    }
}

/// Top-level viewer floating overlay router (Desktop hideable dock vs Mobile movable glass orb).
#[composable]
pub(crate) fn ViewerFloatingOverlay(ctx: ViewerHudContext, is_mobile: bool) {
    if is_mobile {
        MobileFloatingHud(ctx);
    } else {
        DesktopFloatingHud(ctx);
    }
}

/// Desktop floating controls: centered sleek Liquid Glass dock that hides cleanly into a
/// razor-thin top-center translucent glass peek handle.
#[composable]
fn DesktopFloatingHud(ctx: ViewerHudContext) {
    let mode = ctx.hud_mode.get();
    let more_open = ctx.more_open.get();
    let s = ctx.state.stats;
    let e2e_col = latency_color(s.total_e2e_ms);
    let top_pad = 8.0 + ctx.safe_top;

    if mode == HudMode::Hidden {
        // Unobtrusive top-center translucent glass peek pill with generous invisible hit zone.
        Box(
            Modifier::empty()
                .fill_max_width()
                .padding_each(0.0, ctx.safe_top, 0.0, 0.0),
            BoxSpec::new().content_alignment(Alignment::TOP_CENTER),
            {
                let hm = ctx.hud_mode.clone();
                move || {
                    Box(
                        Modifier::empty()
                            .size(Size::new(96.0, 22.0))
                            .clickable_with_indication(Indication::NONE, move |_pt| {
                                hm.set(HudMode::Expanded);
                            }),
                        BoxSpec::new().content_alignment(Alignment::TOP_CENTER),
                        move || {
                            Box(
                                Modifier::empty().padding_each(0.0, 4.0, 0.0, 0.0),
                                BoxSpec::new().content_alignment(Alignment::CENTER),
                                move || {
                                    GlassSurface(
                                        Modifier::empty(),
                                        peek_handle_glass(),
                                        move || {
                                            Row(
                                                Modifier::empty()
                                                    .border(
                                                        1.0,
                                                        Color::rgba(1.0, 1.0, 1.0, 0.16),
                                                        RoundedCornerShape::uniform(8.0),
                                                    )
                                                    .rounded_corners(8.0)
                                                    .padding_symmetric(10.0, 3.0),
                                                RowSpec::new()
                                                    .horizontal_arrangement(
                                                        LinearArrangement::spaced_by(5.0),
                                                    )
                                                    .vertical_alignment(
                                                        VerticalAlignment::CenterVertically,
                                                    ),
                                                move || {
                                                    StatusDot(5.0, e2e_col);
                                                    Box(
                                                        Modifier::empty()
                                                            .size(Size::new(26.0, 3.0))
                                                            .background(Color::rgba(
                                                                1.0, 1.0, 1.0, 0.52,
                                                            ))
                                                            .rounded_corners(1.5),
                                                        BoxSpec::default(),
                                                        || {},
                                                    );
                                                },
                                            );
                                        },
                                    );
                                },
                            );
                        },
                    );
                }
            },
        );
        return;
    }

    // Expanded Desktop Floating Liquid Glass Dock (top-center, away from traffic lights & Apple menu)
    Box(
        Modifier::empty()
            .fill_max_width()
            .padding_each(12.0, top_pad, 12.0, 0.0),
        BoxSpec::new().content_alignment(Alignment::TOP_CENTER),
        move || {
            Column(
                Modifier::empty(),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(6.0))
                    .horizontal_alignment(HorizontalAlignment::CenterHorizontally),
                {
                    let ctx = ctx.clone();
                    move || {
                        let name = ctx.state.connected_name.clone().unwrap_or_default();
                        let path_lbl = ctx.state.active_path.map_or("—", PathKind::label);
                        let zoom_lbl = ctx.zoom_pill_label();
                        let zoomed = ctx.zoom_factor > 1.02 || ctx.is_overscrolled;

                        // Primary floating Liquid Glass capsule
                        GlassSurface(
                            Modifier::empty()
                                .clickable_with_indication(Indication::NONE, |_| {}),
                            hud_dock_glass(LiquidShape::Capsule),
                            {
                                let ctx = ctx.clone();
                                move || {
                                    Row(
                                        Modifier::empty()
                                            .border(
                                                1.0,
                                                DeskPalette::BORDER_GLASS,
                                                RoundedCornerShape::uniform(22.0),
                                            )
                                            .rounded_corners(22.0)
                                            .padding_each(12.0, 6.0, 8.0, 6.0),
                                        RowSpec::new()
                                            .horizontal_arrangement(LinearArrangement::spaced_by(
                                                6.0,
                                            ))
                                            .vertical_alignment(
                                                VerticalAlignment::CenterVertically,
                                            ),
                                        {
                                            let ctx = ctx.clone();
                                            let name = name.clone();
                                            let zoom_lbl = zoom_lbl.clone();
                                            move || {
                                                // Peer + live metric summary pill (tap toggles details drawer)
                                                Row(
                                                    Modifier::empty()
                                                        .padding_each(0.0, 0.0, 2.0, 0.0)
                                                        .clickable_with_indication(
                                                            Indication::NONE,
                                                            {
                                                                let mo = ctx.more_open.clone();
                                                                move |_pt| mo.set(!more_open)
                                                            },
                                                        ),
                                                    RowSpec::new()
                                                        .horizontal_arrangement(
                                                            LinearArrangement::spaced_by(6.0),
                                                        )
                                                        .vertical_alignment(
                                                            VerticalAlignment::CenterVertically,
                                                        ),
                                                    {
                                                        let name = name.clone();
                                                        move || {
                                                            StatusDot(7.0, e2e_col);
                                                            Text(
                                                                name.clone(),
                                                                Modifier::empty(),
                                                                text_style(12.0, Color::WHITE, true),
                                                            );
                                                            Box(
                                                                Modifier::empty()
                                                                    .background(Color::rgba(
                                                                        1.0, 1.0, 1.0, 0.10,
                                                                    ))
                                                                    .rounded_corners(6.0)
                                                                    .padding_symmetric(5.5, 2.0),
                                                                BoxSpec::new().content_alignment(
                                                                    Alignment::CENTER,
                                                                ),
                                                                move || {
                                                                    Text(
                                                                        path_lbl,
                                                                        Modifier::empty(),
                                                                        text_style(
                                                                            10.0,
                                                                            DeskPalette::TEXT_SECONDARY,
                                                                            true,
                                                                        ),
                                                                    );
                                                                },
                                                            );
                                                            Text(
                                                                format!(
                                                                    "{:.1}ms · {:.0}fps",
                                                                    s.total_e2e_ms, s.fps
                                                                ),
                                                                Modifier::empty(),
                                                                text_style(11.0, e2e_col, true),
                                                            );
                                                        }
                                                    },
                                                );

                                                GlassDivider();

                                                // Clipboard Take / Paste
                                                HudChip(
                                                    "Take".into(),
                                                    Some(icons::CLIPBOARD_TAKE),
                                                    false,
                                                    None,
                                                    {
                                                        let h = ctx.host.clone();
                                                        move || h.0.on_take_clipboard()
                                                    },
                                                );
                                                HudChip(
                                                    "Paste".into(),
                                                    Some(icons::CLIPBOARD_PASTE),
                                                    false,
                                                    None,
                                                    {
                                                        let c = ctx.clone();
                                                        move || c.paste_clipboard()
                                                    },
                                                );

                                                GlassDivider();

                                                // Zoom stepper (- / 1.0x / +)
                                                HudCircleButton(
                                                    icons::MINUS,
                                                    26.0,
                                                    DeskPalette::SURFACE_PILL_GLASS,
                                                    Color::rgba(1.0, 1.0, 1.0, 0.10),
                                                    Color::WHITE,
                                                    {
                                                        let c = ctx.clone();
                                                        move || c.zoom_by(0.6667)
                                                    },
                                                );
                                                HudChip(
                                                    zoom_lbl.clone(),
                                                    None,
                                                    zoomed,
                                                    if zoomed {
                                                        Some(Color::rgba(0.18, 0.48, 0.86, 0.92))
                                                    } else {
                                                        None
                                                    },
                                                    {
                                                        let c = ctx.clone();
                                                        move || c.toggle_fill_or_reset()
                                                    },
                                                );
                                                HudCircleButton(
                                                    icons::PLUS,
                                                    26.0,
                                                    DeskPalette::SURFACE_PILL_GLASS,
                                                    Color::rgba(1.0, 1.0, 1.0, 0.10),
                                                    Color::WHITE,
                                                    {
                                                        let c = ctx.clone();
                                                        move || c.zoom_by(1.6)
                                                    },
                                                );

                                                GlassDivider();

                                                // Advanced / Tools drawer toggle
                                                HudCircleButton(
                                                    icons::SLIDERS,
                                                    27.0,
                                                    if more_open {
                                                        DeskPalette::SURFACE_PILL_ACTIVE
                                                    } else {
                                                        DeskPalette::SURFACE_PILL_GLASS
                                                    },
                                                    Color::rgba(1.0, 1.0, 1.0, 0.16),
                                                    Color::WHITE,
                                                    {
                                                        let mo = ctx.more_open.clone();
                                                        move || mo.set(!more_open)
                                                    },
                                                );

                                                // Hide floating controls
                                                HudCircleButton(
                                                    icons::EYE_OFF,
                                                    27.0,
                                                    DeskPalette::SURFACE_PILL_GLASS,
                                                    Color::rgba(1.0, 1.0, 1.0, 0.14),
                                                    DeskPalette::TEXT_PRIMARY,
                                                    {
                                                        let hm = ctx.hud_mode.clone();
                                                        let mo = ctx.more_open.clone();
                                                        let kb = ctx.kbd_open.clone();
                                                        let vf = ctx.viewer_focus.clone();
                                                        move || {
                                                            mo.set(false);
                                                            kb.set(false);
                                                            hm.set(HudMode::Hidden);
                                                            let _ = vf.request_focus();
                                                        }
                                                    },
                                                );

                                                // Disconnect
                                                HudCircleButton(
                                                    icons::POWER,
                                                    27.0,
                                                    Color::rgba(0.76, 0.18, 0.20, 0.92),
                                                    Color::rgba(1.0, 0.45, 0.45, 0.35),
                                                    Color::WHITE,
                                                    {
                                                        let h = ctx.host.clone();
                                                        move || h.0.on_disconnect()
                                                    },
                                                );
                                            }
                                        },
                                    );
                                }
                            },
                        );

                        // Secondary floating Liquid Glass drawer (Codec, Tools, Nav, detailed telemetry)
                        if more_open {
                            DesktopAdvancedDrawer(ctx.clone());
                        }

                        // Soft-keyboard bar if explicitly opened on desktop
                        if ctx.kbd_is_open {
                            SoftKeyboardGlassBar(ctx.clone(), false);
                        }
                    }
                },
            );
        },
    );
}

#[composable]
fn DesktopAdvancedDrawer(ctx: ViewerHudContext) {
    let s = ctx.state.stats;
    let codec = ctx.state.active_codec;
    let e2e_col = latency_color(s.total_e2e_ms);

    GlassSurface(
        Modifier::empty().clickable_with_indication(Indication::NONE, |_| {}),
        hud_dock_glass(LiquidShape::RoundedRect(16.0)),
        move || {
            Column(
                Modifier::empty()
                    .border(
                        1.0,
                        DeskPalette::BORDER_GLASS,
                        RoundedCornerShape::uniform(16.0),
                    )
                    .rounded_corners(16.0)
                    .padding_symmetric(12.0, 8.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(7.0))
                    .horizontal_alignment(HorizontalAlignment::CenterHorizontally),
                {
                    let ctx = ctx.clone();
                    move || {
                        Row(
                            Modifier::empty(),
                            RowSpec::new()
                                .horizontal_arrangement(LinearArrangement::spaced_by(6.0))
                                .vertical_alignment(VerticalAlignment::CenterVertically),
                            {
                                let ctx = ctx.clone();
                                move || {
                                    // Codec modes
                                    for mode in [
                                        CodecMode::Auto,
                                        CodecMode::Tiles,
                                        CodecMode::H264,
                                        CodecMode::Hevc,
                                    ] {
                                        let h = ctx.host.clone();
                                        let active = mode == codec;
                                        HudChip(
                                            mode.label().to_owned(),
                                            None,
                                            active,
                                            None,
                                            move || h.0.on_set_codec(mode),
                                        );
                                    }

                                    GlassDivider();

                                    // Pointer tools & keyboard
                                    HudChip(
                                        "Area".into(),
                                        Some(icons::ZOOM_AREA),
                                        ctx.active_tool == ViewerTool::ZoomArea,
                                        None,
                                        {
                                            let ts = ctx.tool.clone();
                                            let active = ctx.active_tool == ViewerTool::ZoomArea;
                                            move || {
                                                ts.set(if active {
                                                    ViewerTool::Pointer
                                                } else {
                                                    ViewerTool::ZoomArea
                                                });
                                            }
                                        },
                                    );
                                    HudChip(
                                        "Pan".into(),
                                        Some(icons::PAN_MOVE),
                                        ctx.active_tool == ViewerTool::Pan,
                                        None,
                                        {
                                            let ts = ctx.tool.clone();
                                            let active = ctx.active_tool == ViewerTool::Pan;
                                            move || {
                                                ts.set(if active {
                                                    ViewerTool::Pointer
                                                } else {
                                                    ViewerTool::Pan
                                                });
                                            }
                                        },
                                    );
                                    HudChip(
                                        "R-Click".into(),
                                        Some(icons::RIGHT_CLICK),
                                        false,
                                        None,
                                        {
                                            let c = ctx.clone();
                                            move || c.fire_mouse_click(MouseButton::Right)
                                        },
                                    );
                                    HudChip(
                                        "Kbd".into(),
                                        Some(icons::KEYBOARD),
                                        ctx.kbd_is_open,
                                        None,
                                        {
                                            let kb = ctx.kbd_open.clone();
                                            let open = ctx.kbd_is_open;
                                            move || kb.set(!open)
                                        },
                                    );

                                    GlassDivider();

                                    // Android/mobile target nav buttons + Keyframe refresh
                                    for (nav_lbl, nav_btn) in [
                                        ("Back", MouseButton::Back),
                                        ("Home", MouseButton::Middle),
                                        ("Apps", MouseButton::Forward),
                                    ] {
                                        let c = ctx.clone();
                                        HudChip(
                                            nav_lbl.to_owned(),
                                            None,
                                            false,
                                            Some(Color::rgba(0.14, 0.25, 0.36, 0.85)),
                                            move || c.fire_mouse_click(nav_btn),
                                        );
                                    }
                                    HudChip("KF".into(), Some(icons::REFRESH), false, None, {
                                        let h = ctx.host.clone();
                                        move || h.0.on_request_keyframe()
                                    });
                                }
                            },
                        );

                        // Fine telemetry readout
                        Text(
                            format!(
                                "pipe {:.1} ms  ·  e2e {:.1} ms (p95 {:.1})  ·  RTT {:.1} ms  ·  {:.0} fps  ·  {:.1} Mbps",
                                s.pipeline_ms,
                                s.total_e2e_ms,
                                s.p95_e2e_ms,
                                s.rtt_ms,
                                s.fps,
                                s.mbps
                            ),
                            Modifier::empty(),
                            text_style(10.5, e2e_col, false),
                        );
                    }
                },
            );
        },
    );
}

/// Mobile floating controls:
/// - `HudMode::Orb`: single floating movable Liquid Glass circle (drags 1:1, snaps to screen edge,
///   tap opens floating glass control panel).
/// - `HudMode::Expanded`: floating Liquid Glass control panel anchored near the orb + scrim tap-out.
/// - `HudMode::Hidden`: slim translucent edge peek tab tucked on the user's chosen screen edge.
/// - Whenever `kbd_is_open`: compact floating Liquid Glass keyboard accessory strip above the IME.
#[composable]
fn MobileFloatingHud(ctx: ViewerHudContext) {
    let mode = ctx.hud_mode.get();
    let kbd_bar_h = if ctx.kbd_is_open { 46.0 } else { 0.0 };
    let bottom_inset = ctx.safe_bottom + kbd_bar_h;

    let orb_anchor = remember(|| Rc::new(Cell::new(OrbAnchor::default()))).with(Rc::clone);
    let orb_pos_cell = remember(|| {
        let init = resolve_orb_position_for_viewport(
            OrbAnchor::default(),
            ctx.canvas_w,
            ctx.canvas_h,
            ctx.safe_top,
            bottom_inset,
            MOBILE_ORB_DIAMETER,
        );
        Rc::new(Cell::new(init))
    })
    .with(Rc::clone);
    let orb_pos_state = rememberMutableStateOf(|| orb_pos_cell.get());
    let orb_dragging = remember(|| Rc::new(Cell::new(false))).with(Rc::clone);
    let orb_pressed = rememberMutableStateOf(|| false);
    let snap_gen = rememberMutableStateOf(|| 0u64);
    let snap_target = remember(|| Rc::new(Cell::new(orb_pos_cell.get()))).with(Rc::clone);
    let bounds_cell = remember(|| {
        Rc::new(Cell::new((
            ctx.canvas_w,
            ctx.canvas_h,
            ctx.safe_top,
            bottom_inset,
        )))
    })
    .with(Rc::clone);
    let last_bounds = remember(|| Rc::new(Cell::new((0.0f32, 0.0f32, 0.0f32, 0.0f32))))
        .with(Rc::clone);

    let cur_bounds = (ctx.canvas_w, ctx.canvas_h, ctx.safe_top, bottom_inset);
    bounds_cell.set(cur_bounds);

    // Reposition smoothly from the saved logical anchor whenever viewport size or keyboard height
    // changes (and the user is not actively dragging the orb).
    let prev_b = last_bounds.get();
    if !orb_dragging.get()
        && ((prev_b.0 - cur_bounds.0).abs() > 1.0
            || (prev_b.1 - cur_bounds.1).abs() > 1.0
            || (prev_b.2 - cur_bounds.2).abs() > 1.0
            || (prev_b.3 - cur_bounds.3).abs() > 1.0)
    {
        last_bounds.set(cur_bounds);
        let next = resolve_orb_position_for_viewport(
            orb_anchor.get(),
            cur_bounds.0,
            cur_bounds.1,
            cur_bounds.2,
            cur_bounds.3,
            MOBILE_ORB_DIAMETER,
        );
        orb_pos_cell.set(next);
        orb_pos_state.set(next);
    }

    // Smooth ease-out horizontal edge snap after lifting the finger from a drag.
    let s_gen = snap_gen.get();
    LaunchedEffect(s_gen, {
        let pos_cell = orb_pos_cell.clone();
        let pos_state = orb_pos_state.clone();
        let target_cell = snap_target.clone();
        let dragging_cell = orb_dragging.clone();
        move |_| async move {
            if s_gen == 0 {
                return;
            }
            let start = pos_cell.get();
            let target = target_cell.get();
            if (start.0 - target.0).abs() < 0.5 && (start.1 - target.1).abs() < 0.5 {
                pos_cell.set(target);
                pos_state.set(target);
                return;
            }
            const STEPS: usize = 10;
            for step in 1..=STEPS {
                delay(Duration::from_millis(16)).await;
                if dragging_cell.get() {
                    return;
                }
                let t = step as f32 / STEPS as f32;
                let eased = 1.0 - (1.0 - t).powi(3);
                let nx = start.0 + (target.0 - start.0) * eased;
                let ny = start.1 + (target.1 - start.1) * eased;
                pos_cell.set((nx, ny));
                pos_state.set((nx, ny));
            }
        }
    });

    let (orb_x, orb_y) = orb_pos_state.get();
    let e2e_col = latency_color(ctx.state.stats.total_e2e_ms);
    let active_tool_ring = ctx.active_tool != ViewerTool::Pointer || ctx.kbd_is_open;

    // 1. Floating Soft Keyboard Accessory Bar above the mobile keyboard (stays visible & usable
    // even when the control panel collapses back into the glass orb!)
    if ctx.kbd_is_open {
        Box(
            Modifier::empty()
                .fill_max_size()
                .padding_each(8.0, 0.0, 8.0, ctx.safe_bottom + 6.0),
            BoxSpec::new().content_alignment(Alignment::BOTTOM_CENTER),
            {
                let ctx = ctx.clone();
                move || {
                    SoftKeyboardGlassBar(ctx.clone(), true);
                }
            },
        );
    }

    match mode {
        HudMode::Hidden => {
            // Minimal edge-docked translucent glass peek tab on the user's chosen screen edge.
            let anchor = orb_anchor.get();
            let tab_w = 14.0;
            let tab_h = 52.0;
            let hit_w = 28.0;
            let hit_h = 68.0;
            let tab_x = if anchor.dock_right {
                (ctx.canvas_w - hit_w).max(0.0)
            } else {
                0.0
            };
            let tab_y = orb_y.clamp(
                ctx.safe_top + 12.0,
                (ctx.canvas_h - bottom_inset - hit_h - 12.0).max(ctx.safe_top + 12.0),
            );
            let hm = ctx.hud_mode.clone();
            Box(
                Modifier::empty()
                    .offset(tab_x, tab_y)
                    .size(Size::new(hit_w, hit_h))
                    .clickable_with_indication(Indication::NONE, move |_pt| {
                        hm.set(HudMode::Orb);
                    }),
                BoxSpec::new().content_alignment(if anchor.dock_right {
                    Alignment::CENTER_END
                } else {
                    Alignment::CENTER_START
                }),
                move || {
                    GlassSurface(
                        Modifier::empty()
                            .padding_each(
                                if anchor.dock_right { 0.0 } else { 3.0 },
                                0.0,
                                if anchor.dock_right { 3.0 } else { 0.0 },
                                0.0,
                            ),
                        peek_handle_glass(),
                        move || {
                            Column(
                                Modifier::empty()
                                    .size(Size::new(tab_w, tab_h))
                                    .border(
                                        1.0,
                                        Color::rgba(1.0, 1.0, 1.0, 0.22),
                                        RoundedCornerShape::uniform(7.0),
                                    )
                                    .rounded_corners(7.0),
                                ColumnSpec::new()
                                    .vertical_arrangement(LinearArrangement::spaced_by(4.0))
                                    .horizontal_alignment(HorizontalAlignment::CenterHorizontally),
                                move || {
                                    Box(Modifier::empty().weight(1.0), BoxSpec::default(), || {});
                                    StatusDot(5.0, e2e_col);
                                    Box(
                                        Modifier::empty()
                                            .size(Size::new(3.0, 18.0))
                                            .background(Color::rgba(1.0, 1.0, 1.0, 0.58))
                                            .rounded_corners(1.5),
                                        BoxSpec::default(),
                                        || {},
                                    );
                                    Box(Modifier::empty().weight(1.0), BoxSpec::default(), || {});
                                },
                            );
                        },
                    );
                },
            );
        }

        HudMode::Orb => {
            // Single floating movable Liquid Glass Control Circle (AssistiveTouch-style)
            let is_pressed = orb_pressed.get();
            let pos_cell_in = orb_pos_cell.clone();
            let pos_state_in = orb_pos_state.clone();
            let anchor_in = orb_anchor.clone();
            let dragging_in = orb_dragging.clone();
            let pressed_in = orb_pressed.clone();
            let snap_gen_in = snap_gen.clone();
            let snap_target_in = snap_target.clone();
            let bounds_in = bounds_cell.clone();
            let hm_in = ctx.hud_mode.clone();

            Box(
                Modifier::empty()
                    .offset(orb_x, orb_y)
                    .size(Size::new(MOBILE_ORB_DIAMETER, MOBILE_ORB_DIAMETER))
                    .graphics_layer(move || GraphicsLayer {
                        scale_x: if is_pressed { 1.08 } else { 1.0 },
                        scale_y: if is_pressed { 1.08 } else { 1.0 },
                        alpha: if is_pressed { 1.0 } else { 0.88 },
                        ..Default::default()
                    })
                    .pointer_input((), move |scope| {
                        let pos_cell = pos_cell_in.clone();
                        let pos_state = pos_state_in.clone();
                        let anchor = anchor_in.clone();
                        let dragging = dragging_in.clone();
                        let pressed = pressed_in.clone();
                        let snap_gen = snap_gen_in.clone();
                        let snap_target = snap_target_in.clone();
                        let bounds = bounds_in.clone();
                        let hm = hm_in.clone();
                        async move {
                            scope
                                .await_pointer_event_scope(|await_scope| async move {
                                    let mut active_id = None;
                                    let mut down_global = (0.0f32, 0.0f32);
                                    let mut down_origin = (0.0f32, 0.0f32);
                                    let mut moved_past_slop = false;
                                    loop {
                                        let ev = await_scope.await_pointer_event().await;
                                        ev.consume();
                                        match ev.kind {
                                            PointerEventKind::Down => {
                                                if active_id.is_none() {
                                                    active_id = Some(ev.id);
                                                    down_global =
                                                        (ev.global_position.x, ev.global_position.y);
                                                    down_origin = pos_cell.get();
                                                    moved_past_slop = false;
                                                    dragging.set(true);
                                                    pressed.set(true);
                                                }
                                            }
                                            PointerEventKind::Move => {
                                                if active_id == Some(ev.id) {
                                                    let dx = ev.global_position.x - down_global.0;
                                                    let dy = ev.global_position.y - down_global.1;
                                                    if !moved_past_slop
                                                        && dx.hypot(dy) >= ORB_DRAG_SLOP_DP
                                                    {
                                                        moved_past_slop = true;
                                                    }
                                                    if moved_past_slop {
                                                        let (vw, vh, st, bi) = bounds.get();
                                                        let next = clamp_orb_position(
                                                            down_origin.0 + dx,
                                                            down_origin.1 + dy,
                                                            vw,
                                                            vh,
                                                            st,
                                                            bi,
                                                            MOBILE_ORB_DIAMETER,
                                                        );
                                                        pos_cell.set(next);
                                                        pos_state.set(next);
                                                    }
                                                }
                                            }
                                            PointerEventKind::Up | PointerEventKind::Cancel => {
                                                if active_id == Some(ev.id) {
                                                    active_id = None;
                                                    dragging.set(false);
                                                    pressed.set(false);
                                                    if !moved_past_slop
                                                        && ev.kind == PointerEventKind::Up
                                                    {
                                                        hm.set(HudMode::Expanded);
                                                    } else {
                                                        let (vw, vh, st, bi) = bounds.get();
                                                        let cur = pos_cell.get();
                                                        let (sx, sy, new_anchor) = snap_orb_to_edge(
                                                            cur.0,
                                                            cur.1,
                                                            vw,
                                                            vh,
                                                            st,
                                                            bi,
                                                            MOBILE_ORB_DIAMETER,
                                                        );
                                                        anchor.set(new_anchor);
                                                        snap_target.set((sx, sy));
                                                        snap_gen.set(snap_gen.get().wrapping_add(1));
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                })
                                .await;
                        }
                    }),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                move || {
                    GlassSurface(
                        Modifier::empty().fill_max_size(),
                        control_orb_glass(is_pressed),
                        move || {
                            Box(
                                Modifier::empty()
                                    .fill_max_size()
                                    .border(
                                        if active_tool_ring { 1.6 } else { 0.75 },
                                        if active_tool_ring {
                                            DeskPalette::ACCENT_BORDER
                                        } else {
                                            Color::rgba(1.0, 1.0, 1.0, 0.16)
                                        },
                                        RoundedCornerShape::uniform(MOBILE_ORB_DIAMETER * 0.5),
                                    )
                                    .rounded_corners(MOBILE_ORB_DIAMETER * 0.5),
                                BoxSpec::new().content_alignment(Alignment::CENTER),
                                move || {
                                    // Concentric glass control glyph
                                    Glyph(
                                        icons::CONTROL_ORB,
                                        24.0,
                                        Color::rgba(1.0, 1.0, 1.0, 0.94),
                                    );
                                    // Live latency dot nestled on the upper-right inner rim
                                    Box(
                                        Modifier::empty()
                                            .fill_max_size()
                                            .padding_each(0.0, 8.5, 8.5, 0.0),
                                        BoxSpec::new().content_alignment(Alignment::TOP_END),
                                        move || {
                                            StatusDot(6.5, e2e_col);
                                        },
                                    );
                                },
                            );
                        },
                    );
                },
            );
        }

        HudMode::Expanded => {
            // Transparent scrim absorbs outside taps and collapses back into the movable orb.
            let hm_scrim = ctx.hud_mode.clone();
            Box(
                Modifier::empty()
                    .fill_max_size()
                    .background(Color::rgba(0.0, 0.0, 0.0, 0.22))
                    .clickable_with_indication(Indication::NONE, move |_pt| {
                        hm_scrim.set(HudMode::Orb);
                    }),
                BoxSpec::default(),
                || {},
            );

            let panel_w = (ctx.canvas_w - 24.0).clamp(264.0, 352.0);
            let more_open = ctx.more_open.get();
            let est_panel_h = if more_open { 286.0 } else { 206.0 };
            let (px, py) = compute_mobile_panel_origin(
                orb_y,
                ctx.canvas_w,
                ctx.canvas_h,
                ctx.safe_top,
                bottom_inset,
                panel_w,
                est_panel_h,
            );

            Box(
                Modifier::empty()
                    .offset(px, py)
                    .width_in(panel_w, panel_w),
                BoxSpec::new().content_alignment(Alignment::TOP_START),
                move || {
                    MobileExpandedGlassPanel(ctx.clone());
                },
            );
        }
    }
}

#[composable]
fn MobileExpandedGlassPanel(ctx: ViewerHudContext) {
    let s = ctx.state.stats;
    let e2e_col = latency_color(s.total_e2e_ms);
    let name = ctx.state.connected_name.clone().unwrap_or_default();
    let path_lbl = ctx.state.active_path.map_or("—", PathKind::label);
    let more_open = ctx.more_open.get();
    let zoom_lbl = ctx.zoom_pill_label();
    let zoomed = ctx.zoom_factor > 1.02 || ctx.is_overscrolled;
    let codec = ctx.state.active_codec;

    GlassSurface(
        Modifier::empty()
            .fill_max_width()
            .clickable_with_indication(Indication::NONE, |_| {}),
        hud_dock_glass(LiquidShape::RoundedRect(24.0)),
        move || {
            Column(
                Modifier::empty()
                    .fill_max_width()
                    .border(
                        1.0,
                        Color::rgba(1.0, 1.0, 1.0, 0.22),
                        RoundedCornerShape::uniform(24.0),
                    )
                    .rounded_corners(24.0)
                    .padding(14.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(11.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                {
                    let ctx = ctx.clone();
                    let name = name.clone();
                    let zoom_lbl = zoom_lbl.clone();
                    move || {
                        // Row 1: Peer status header + Hide / Collapse / Disconnect circles
                        Row(
                            Modifier::empty().fill_max_width(),
                            RowSpec::new()
                                .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                                .vertical_alignment(VerticalAlignment::CenterVertically),
                            {
                                let ctx = ctx.clone();
                                let name = name.clone();
                                move || {
                                    StatusDot(8.0, e2e_col);
                                    Column(
                                        Modifier::empty().weight(1.0),
                                        ColumnSpec::new()
                                            .vertical_arrangement(LinearArrangement::spaced_by(1.5))
                                            .horizontal_alignment(HorizontalAlignment::Start),
                                        {
                                            let name = name.clone();
                                            move || {
                                                Text(
                                                    name.clone(),
                                                    Modifier::empty(),
                                                    text_style(13.5, Color::WHITE, true),
                                                );
                                                Text(
                                                    format!(
                                                        "{path_lbl} · {:.1} ms · {:.0} fps",
                                                        s.total_e2e_ms, s.fps
                                                    ),
                                                    Modifier::empty(),
                                                    text_style(10.5, e2e_col, false),
                                                );
                                            }
                                        },
                                    );
                                    // Hide to screen-edge tab
                                    HudCircleButton(
                                        icons::EYE_OFF,
                                        30.0,
                                        DeskPalette::SURFACE_PILL_GLASS,
                                        Color::rgba(1.0, 1.0, 1.0, 0.14),
                                        DeskPalette::TEXT_PRIMARY,
                                        {
                                            let hm = ctx.hud_mode.clone();
                                            move || hm.set(HudMode::Hidden)
                                        },
                                    );
                                    // Collapse back to floating glass circle
                                    HudCircleButton(
                                        icons::CLOSE,
                                        30.0,
                                        DeskPalette::SURFACE_PILL_GLASS,
                                        Color::rgba(1.0, 1.0, 1.0, 0.14),
                                        Color::WHITE,
                                        {
                                            let hm = ctx.hud_mode.clone();
                                            move || hm.set(HudMode::Orb)
                                        },
                                    );
                                    // Disconnect
                                    HudCircleButton(
                                        icons::POWER,
                                        30.0,
                                        Color::rgba(0.76, 0.18, 0.20, 0.92),
                                        Color::rgba(1.0, 0.45, 0.45, 0.35),
                                        Color::WHITE,
                                        {
                                            let h = ctx.host.clone();
                                            move || h.0.on_disconnect()
                                        },
                                    );
                                }
                            },
                        );

                        // Row 2: 4-tile quick action glass grid (Keyboard, Take, Paste, R-Click)
                        Row(
                            Modifier::empty().fill_max_width(),
                            RowSpec::new()
                                .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                                .vertical_alignment(VerticalAlignment::CenterVertically),
                            {
                                let ctx = ctx.clone();
                                move || {
                                    MobileActionTile(
                                        icons::KEYBOARD,
                                        "Keyboard".into(),
                                        ctx.kbd_is_open,
                                        {
                                            let kb = ctx.kbd_open.clone();
                                            let hm = ctx.hud_mode.clone();
                                            let was_open = ctx.kbd_is_open;
                                            move || {
                                                let next_open = !was_open;
                                                kb.set(next_open);
                                                if next_open {
                                                    // Collapse panel back into glass circle so the
                                                    // user sees the remote screen cleanly above IME.
                                                    hm.set(HudMode::Orb);
                                                }
                                            }
                                        },
                                    );
                                    MobileActionTile(
                                        icons::CLIPBOARD_TAKE,
                                        "Take".into(),
                                        false,
                                        {
                                            let h = ctx.host.clone();
                                            let hm = ctx.hud_mode.clone();
                                            move || {
                                                h.0.on_take_clipboard();
                                                hm.set(HudMode::Orb);
                                            }
                                        },
                                    );
                                    MobileActionTile(
                                        icons::CLIPBOARD_PASTE,
                                        "Paste".into(),
                                        false,
                                        {
                                            let c = ctx.clone();
                                            move || {
                                                c.paste_clipboard();
                                                c.hud_mode.set(HudMode::Orb);
                                            }
                                        },
                                    );
                                    MobileActionTile(
                                        icons::RIGHT_CLICK,
                                        "R-Click".into(),
                                        false,
                                        {
                                            let c = ctx.clone();
                                            move || {
                                                c.fire_mouse_click(MouseButton::Right);
                                                c.hud_mode.set(HudMode::Orb);
                                            }
                                        },
                                    );
                                }
                            },
                        );

                        // Row 3: Zoom stepper + Area / Pan tools + Advanced chevron
                        Row(
                            Modifier::empty().fill_max_width(),
                            RowSpec::new()
                                .horizontal_arrangement(LinearArrangement::spaced_by(6.0))
                                .vertical_alignment(VerticalAlignment::CenterVertically),
                            {
                                let ctx = ctx.clone();
                                let zoom_lbl = zoom_lbl.clone();
                                move || {
                                    HudCircleButton(
                                        icons::MINUS,
                                        32.0,
                                        DeskPalette::SURFACE_PILL_GLASS,
                                        Color::rgba(1.0, 1.0, 1.0, 0.12),
                                        Color::WHITE,
                                        {
                                            let c = ctx.clone();
                                            move || c.zoom_by(0.6667)
                                        },
                                    );
                                    HudChip(
                                        zoom_lbl.clone(),
                                        None,
                                        zoomed,
                                        if zoomed {
                                            Some(Color::rgba(0.18, 0.48, 0.86, 0.92))
                                        } else {
                                            None
                                        },
                                        {
                                            let c = ctx.clone();
                                            move || c.toggle_fill_or_reset()
                                        },
                                    );
                                    HudCircleButton(
                                        icons::PLUS,
                                        32.0,
                                        DeskPalette::SURFACE_PILL_GLASS,
                                        Color::rgba(1.0, 1.0, 1.0, 0.12),
                                        Color::WHITE,
                                        {
                                            let c = ctx.clone();
                                            move || c.zoom_by(1.6)
                                        },
                                    );

                                    Box(Modifier::empty().weight(1.0), BoxSpec::default(), || {});

                                    HudChip(
                                        "Area".into(),
                                        Some(icons::ZOOM_AREA),
                                        ctx.active_tool == ViewerTool::ZoomArea,
                                        None,
                                        {
                                            let ts = ctx.tool.clone();
                                            let hm = ctx.hud_mode.clone();
                                            let active = ctx.active_tool == ViewerTool::ZoomArea;
                                            move || {
                                                let next = if active {
                                                    ViewerTool::Pointer
                                                } else {
                                                    ViewerTool::ZoomArea
                                                };
                                                ts.set(next);
                                                if next != ViewerTool::Pointer {
                                                    hm.set(HudMode::Orb);
                                                }
                                            }
                                        },
                                    );
                                    HudChip(
                                        "Pan".into(),
                                        Some(icons::PAN_MOVE),
                                        ctx.active_tool == ViewerTool::Pan,
                                        None,
                                        {
                                            let ts = ctx.tool.clone();
                                            let hm = ctx.hud_mode.clone();
                                            let active = ctx.active_tool == ViewerTool::Pan;
                                            move || {
                                                let next = if active {
                                                    ViewerTool::Pointer
                                                } else {
                                                    ViewerTool::Pan
                                                };
                                                ts.set(next);
                                                if next != ViewerTool::Pointer {
                                                    hm.set(HudMode::Orb);
                                                }
                                            }
                                        },
                                    );
                                    HudCircleButton(
                                        if more_open {
                                            icons::CHEVRON_UP
                                        } else {
                                            icons::SLIDERS
                                        },
                                        32.0,
                                        if more_open {
                                            DeskPalette::SURFACE_PILL_ACTIVE
                                        } else {
                                            DeskPalette::SURFACE_PILL_GLASS
                                        },
                                        Color::rgba(1.0, 1.0, 1.0, 0.14),
                                        Color::WHITE,
                                        {
                                            let mo = ctx.more_open.clone();
                                            move || mo.set(!more_open)
                                        },
                                    );
                                }
                            },
                        );

                        // Optional Row 4: Stream codec, remote nav, KF, detailed telemetry
                        if more_open {
                            Box(
                                Modifier::empty()
                                    .fill_max_width()
                                    .height(1.0)
                                    .background(Color::rgba(1.0, 1.0, 1.0, 0.10)),
                                BoxSpec::default(),
                                || {},
                            );
                            Row(
                                Modifier::empty().fill_max_width(),
                                RowSpec::new()
                                    .horizontal_arrangement(LinearArrangement::spaced_by(6.0))
                                    .vertical_alignment(VerticalAlignment::CenterVertically),
                                {
                                    let ctx = ctx.clone();
                                    move || {
                                        for mode in [
                                            CodecMode::Auto,
                                            CodecMode::Tiles,
                                            CodecMode::H264,
                                            CodecMode::Hevc,
                                        ] {
                                            let h = ctx.host.clone();
                                            let active = mode == codec;
                                            HudChip(
                                                mode.label().to_owned(),
                                                None,
                                                active,
                                                None,
                                                move || h.0.on_set_codec(mode),
                                            );
                                        }
                                        Box(
                                            Modifier::empty().weight(1.0),
                                            BoxSpec::default(),
                                            || {},
                                        );
                                        HudChip("KF".into(), Some(icons::REFRESH), false, None, {
                                            let h = ctx.host.clone();
                                            move || h.0.on_request_keyframe()
                                        });
                                    }
                                },
                            );
                            Row(
                                Modifier::empty().fill_max_width(),
                                RowSpec::new()
                                    .horizontal_arrangement(LinearArrangement::spaced_by(6.0))
                                    .vertical_alignment(VerticalAlignment::CenterVertically),
                                {
                                    let ctx = ctx.clone();
                                    move || {
                                        for (nav_lbl, nav_btn) in [
                                            ("Back", MouseButton::Back),
                                            ("Home", MouseButton::Middle),
                                            ("Apps", MouseButton::Forward),
                                        ] {
                                            let c = ctx.clone();
                                            HudChip(
                                                nav_lbl.to_owned(),
                                                None,
                                                false,
                                                Some(Color::rgba(0.14, 0.25, 0.36, 0.85)),
                                                move || c.fire_mouse_click(nav_btn),
                                            );
                                        }
                                        Box(
                                            Modifier::empty().weight(1.0),
                                            BoxSpec::default(),
                                            || {},
                                        );
                                        Text(
                                            format!(
                                                "RTT {:.1}ms · {:.1}Mb",
                                                s.rtt_ms, s.mbps
                                            ),
                                            Modifier::empty(),
                                            text_style(10.0, DeskPalette::TEXT_SECONDARY, false),
                                        );
                                    }
                                },
                            );
                        }
                    }
                },
            );
        },
    );
}

#[composable]
fn MobileActionTile(
    icon: &'static str,
    label: String,
    active: bool,
    on_click: impl Fn() + 'static,
) {
    let fill = if active {
        DeskPalette::SURFACE_PILL_ACTIVE
    } else {
        Color::rgba(1.0, 1.0, 1.0, 0.09)
    };
    let border = if active {
        Color::rgba(1.0, 1.0, 1.0, 0.28)
    } else {
        Color::rgba(1.0, 1.0, 1.0, 0.11)
    };
    Column(
        Modifier::empty()
            .weight(1.0)
            .background(fill)
            .border(1.0, border, RoundedCornerShape::uniform(14.0))
            .rounded_corners(14.0)
            .padding_symmetric(6.0, 10.0)
            .clickable(move |_pt| on_click()),
        ColumnSpec::new()
            .vertical_arrangement(LinearArrangement::spaced_by(5.0))
            .horizontal_alignment(HorizontalAlignment::CenterHorizontally),
        move || {
            Glyph(icon, 18.0, Color::WHITE);
            Text(
                label.clone(),
                Modifier::empty(),
                text_style(10.5, Color::WHITE, active),
            );
        },
    );
}

/// Compact floating Liquid Glass soft-keyboard accessory bar with quick modifier/special keys.
#[composable]
fn SoftKeyboardGlassBar(ctx: ViewerHudContext, full_width: bool) {
    let container_mod = if full_width {
        Modifier::empty().fill_max_width()
    } else {
        Modifier::empty()
    };
    GlassSurface(
        container_mod.clickable_with_indication(Indication::NONE, |_| {}),
        hud_dock_glass(LiquidShape::RoundedRect(14.0)),
        move || {
            Row(
                Modifier::empty()
                    .border(
                        1.0,
                        DeskPalette::BORDER_GLASS,
                        RoundedCornerShape::uniform(14.0),
                    )
                    .rounded_corners(14.0)
                    .padding_symmetric(8.0, 6.0),
                RowSpec::new()
                    .horizontal_arrangement(LinearArrangement::spaced_by(5.0))
                    .vertical_alignment(VerticalAlignment::CenterVertically),
                {
                    let ctx = ctx.clone();
                    move || {
                        BasicTextFieldWithOptions(
                            ctx.kbd_state,
                            Modifier::empty()
                                .focus_requester(&ctx.kbd_focus)
                                .size(Size::new(66.0, 26.0))
                                .background(Color::rgba(0.06, 0.08, 0.12, 0.90))
                                .border(
                                    1.0,
                                    Color::rgba(1.0, 1.0, 1.0, 0.16),
                                    RoundedCornerShape::uniform(8.0),
                                )
                                .rounded_corners(8.0)
                                .padding_symmetric(6.0, 3.0),
                            BasicTextFieldOptions {
                                text_style: text_style(11.0, Color::WHITE, false),
                                line_limits: TextFieldLineLimits::SingleLine,
                                show_keyboard_on_focus: true,
                                keyboard_options: KeyboardOptions {
                                    keyboard_type: KeyboardType::Text,
                                    capitalization: KeyboardCapitalization::None,
                                    auto_correct: false,
                                    ime_action: ImeAction::Send,
                                    content_type: None,
                                },
                                on_keyboard_action: Some(ctx.kbd_action.clone()),
                                ..BasicTextFieldOptions::default()
                            },
                        );
                        for (lbl, key, m) in [
                            ("Esc", DeskKey::Escape, 0u8),
                            ("Tab", DeskKey::Tab, 0u8),
                            ("Ret", DeskKey::Enter, 0u8),
                            ("Bksp", DeskKey::Backspace, 0u8),
                            ("^C", DeskKey::Char(b'c'), mods::CTRL),
                            ("⌘V", DeskKey::Char(b'v'), mods::META),
                        ] {
                            let hk = ctx.host.clone();
                            HudChip(lbl.to_owned(), None, false, None, move || {
                                hk.0.on_input(InputAction::Key {
                                    key,
                                    pressed: true,
                                    modifiers: m,
                                });
                                hk.0.on_input(InputAction::Key {
                                    key,
                                    pressed: false,
                                    modifiers: m,
                                });
                            });
                        }
                        let ko = ctx.kbd_open.clone();
                        let vf = ctx.viewer_focus.clone();
                        HudChip(
                            "Done".into(),
                            None,
                            true,
                            Some(DeskPalette::ACCENT),
                            move || {
                                ko.set(false);
                                let _ = vf.request_focus();
                            },
                        );
                    }
                },
            );
        },
    );
}

#[composable]
fn GlassDivider() {
    Box(
        Modifier::empty()
            .size(Size::new(1.0, 18.0))
            .background(Color::rgba(1.0, 1.0, 1.0, 0.14)),
        BoxSpec::default(),
        || {},
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_orb_clamps_cleanly_inside_safe_area_and_above_keyboard() {
        // iPhone portrait (440x956 dp, safe_top=59, open keyboard leaves canvas_h=620, bar=46).
        let (x, y) = clamp_orb_position(-40.0, 800.0, 440.0, 620.0, 59.0, 46.0, MOBILE_ORB_DIAMETER);
        assert_eq!(x, ORB_EDGE_MARGIN);
        assert_eq!(y, 620.0 - MOBILE_ORB_DIAMETER - 46.0 - ORB_EDGE_MARGIN);

        // Dragging past top-right clamps cleanly below Dynamic Island & inside right margin.
        let (x2, y2) = clamp_orb_position(999.0, 0.0, 440.0, 956.0, 59.0, 34.0, MOBILE_ORB_DIAMETER);
        assert_eq!(x2, 440.0 - MOBILE_ORB_DIAMETER - ORB_EDGE_MARGIN);
        assert_eq!(y2, 59.0 + ORB_EDGE_MARGIN);
    }

    #[test]
    fn mobile_orb_snaps_to_nearest_horizontal_edge_and_preserves_vertical_fraction() {
        // Released on left half -> snaps to left edge.
        let (sx_l, sy_l, anchor_l) =
            snap_orb_to_edge(110.0, 420.0, 440.0, 956.0, 59.0, 34.0, MOBILE_ORB_DIAMETER);
        assert_eq!(sx_l, ORB_EDGE_MARGIN);
        assert!((sy_l - 420.0).abs() < 0.01);
        assert!(!anchor_l.dock_right);

        // Released on right half -> snaps to right edge.
        let (sx_r, sy_r, anchor_r) =
            snap_orb_to_edge(260.0, 420.0, 440.0, 956.0, 59.0, 34.0, MOBILE_ORB_DIAMETER);
        assert_eq!(sx_r, 440.0 - MOBILE_ORB_DIAMETER - ORB_EDGE_MARGIN);
        assert!((sy_r - 420.0).abs() < 0.01);
        assert!(anchor_r.dock_right);

        // Round-trip resolution reproduces exact position.
        let (rx, ry) = resolve_orb_position_for_viewport(
            anchor_r,
            440.0,
            956.0,
            59.0,
            34.0,
            MOBILE_ORB_DIAMETER,
        );
        assert!((rx - sx_r).abs() < 0.01);
        assert!((ry - sy_r).abs() < 0.01);
    }

    #[test]
    fn mobile_panel_origin_stays_inside_viewport_at_extremes() {
        let (px_top, py_top) =
            compute_mobile_panel_origin(70.0, 440.0, 956.0, 59.0, 34.0, 352.0, 220.0);
        assert!((px_top - 44.0).abs() < 0.1);
        assert_eq!(py_top, 69.0);

        let (_px_bot, py_bot) =
            compute_mobile_panel_origin(880.0, 440.0, 956.0, 59.0, 34.0, 352.0, 220.0);
        assert_eq!(py_bot, 956.0 - 220.0 - 34.0 - 10.0);
    }

    #[test]
    fn mobile_layout_detection_handles_devices_and_desktop_windows() {
        // Explicit mobile flags always pick mobile orb layout (portrait or landscape).
        assert!(is_mobile_hud_layout(true, false, 956.0, 440.0));
        assert!(is_mobile_hud_layout(false, true, 956.0, 440.0));
        // Normal desktop window picks desktop dock layout.
        assert!(!is_mobile_hud_layout(false, false, 1280.0, 760.0));
        assert!(!is_mobile_hud_layout(false, false, 900.0, 650.0));
        // Narrow portrait desktop window adapts gracefully to mobile orb layout.
        assert!(is_mobile_hud_layout(false, false, 430.0, 860.0));
    }

    #[test]
    fn hud_top_clearance_shrinks_when_hidden_or_collapsed_to_orb() {
        let mobile_orb = compute_hud_top_clearance(true, HudMode::Orb, false, false, 59.0);
        let mobile_open = compute_hud_top_clearance(true, HudMode::Expanded, false, false, 59.0);
        assert!(mobile_orb < 80.0);
        assert!(mobile_open > mobile_orb + 100.0);

        let desk_hidden = compute_hud_top_clearance(false, HudMode::Hidden, false, false, 0.0);
        let desk_shown = compute_hud_top_clearance(false, HudMode::Expanded, false, false, 0.0);
        assert!(desk_hidden < 30.0);
        assert!(desk_shown > desk_hidden + 30.0);
    }
}
