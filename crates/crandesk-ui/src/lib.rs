//! Shared Cranpose UI for CranDesk across macOS, Linux, CranOS, iOS, and Android.
//!
//! Uses a thin [`DeskUiHost`] adapter so the exact same composables run inside CranOS's
//! bare-metal kernel, macOS/Linux desktop windows, iOS, and Android.

use cranpose::prelude::*;
use cranpose::text::{FontWeight, TextUnit};
use cranpose_core::{LaunchedEffect, delay, remember, rememberMutableStateOf};
use cranpose_ui::{
    Alignment, Axis, BasicTextFieldDecorated, BasicTextFieldOptions, BasicTextFieldWithOptions,
    BitmapPainter, BoxSpec, BoxWithConstraints, Color, ColumnSpec, ContentScale, FocusRequester,
    GraphicsLayer, HorizontalAlignment, ImageBitmap, ImeAction, Key as UiKey, KeyEvent,
    KeyEventType, KeyboardActionHandler, KeyboardCapitalization, KeyboardOptions, KeyboardType,
    LinearArrangement, Modifier, PointerButton, PointerEventKind, PointerId, PointerSource,
    RoundedCornerShape, RowSpec, ScrollState, Size, TextFieldLineLimits, TextFieldState,
    TransformOrigin, VerticalAlignment,
    clipboard_session::ClipboardManager,
    local_density, local_ime_insets, local_safe_area_insets,
    widgets::{Scrollbar, ScrollbarColors, ScrollbarSpec},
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

/// One connected ADB Android phone/tablet eligible for 1-click native control (`CranDeskShellMain`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbAndroidCard {
    pub serial: String,
    pub model: String,
    pub transport: String,
}

/// Snapshot of the live viewer/lobby state pulled into Cranpose composition.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeskUiState {
    pub self_name: String,
    pub self_ip: String,
    pub host_running: bool,
    pub host_port: u16,
    pub peers: Vec<PeerCard>,
    pub usb_android_devices: Vec<UsbAndroidCard>,
    pub pending_approvals: Vec<PendingApprovalUi>,
    pub trusted_peers: Vec<TrustedPeerUi>,
    pub connected_name: Option<String>,
    pub active_path: Option<PathKind>,
    pub active_addr: String,
    pub active_codec: CodecMode,
    pub frame_size: (u32, u32),
    pub display_size: (u32, u32),
    pub cursor_disp: (f32, f32),
    pub region: (f32, f32, f32, f32),
    /// Normalized region of the video frame currently presented on screen (lags `region` until
    /// the host's matching region-tagged frame presents on GPU).
    pub stream_region: (f32, f32, f32, f32),
    pub stats: LatencySnapshot,
    pub status_line: String,
    pub show_hud: bool,
    pub safe_top_dp: f32,
    pub using_hw_video: bool,
    pub autostart_supported: bool,
    pub autostart_enabled: bool,
    /// `Some(true/false)` on Android indicating whether `CranDeskAccessibilityService` is enabled.
    pub android_control_ready: Option<bool>,
    /// `Some(true/false)` on Android indicating whether the built-in iOS Bluetooth HID bridge is active.
    pub android_bt_hid_running: Option<bool>,
    /// `true` on iOS devices so the Lobby shows live Bluetooth HID control bridge status.
    pub is_ios: bool,
    /// Address of a discovered LAN Bluetooth HID bridge (`crandesk-bt-hid` or Android BT HID) on iOS.
    pub ios_hid_bridge: Option<String>,
}

/// Platform adapter backing [`CranDeskApp`].
pub trait DeskUiHost {
    fn state(&self) -> DeskUiState;
    /// Lightweight monotonic epoch bumped only when UI-visible state changes (cursor, tiles,
    /// HUD stats, status, approvals). Returning `0` falls back to periodic polling.
    fn ui_epoch(&self) -> u64 {
        0
    }
    fn current_frame(&self) -> Option<ImageBitmap>;
    fn cursor_overlay(&self) -> Option<(f32, f32, Option<ImageBitmap>)>;
    /// Returns active low-latency decoded hardware video frames when in H.264/HEVC mode.
    fn video_frames(&self) -> Option<cranpose::DecodedFrames> {
        None
    }
    /// Called on the exact GPU presentation turn when a decoded hardware video frame becomes
    /// visible. Returns `Some(stream_region)` when the frame carries a known region tag (`1..=7`)
    /// so the UI drops any zoom-preview transform on the exact same VSync with zero jump-back.
    fn on_video_frame_presented(
        &self,
        _metadata: u64,
        _width: u32,
        _height: u32,
    ) -> Option<(f32, f32, f32, f32)> {
        None
    }
    fn on_refresh_peers(&self);
    fn on_connect(&self, endpoint: String);
    fn on_connect_usb_android(&self, _serial: String) {}
    fn on_open_android_control_settings(&self) {}
    fn on_toggle_android_bt_hid(&self) {}
    fn on_disconnect(&self);
    fn on_toggle_host(&self);
    fn on_toggle_autostart(&self) {}
    fn on_set_codec(&self, codec: CodecMode);
    fn on_request_keyframe(&self);
    fn on_set_region(&self, _x: f32, _y: f32, _w: f32, _h: f32) {}
    fn on_viewport_size(&self, _width_px: u32, _height_px: u32) {}
    fn on_take_clipboard(&self) {}
    fn on_paste_clipboard(&self, _text: String) {}
    fn take_received_clipboard(&self) -> Option<String> {
        None
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewerTool {
    Pointer,
    ZoomArea,
    Pan,
}

fn sanitize_region(x: f32, y: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
    crandesk_proto::message::sanitize_region(x, y, w, h)
}

/// Allows panning the virtual camera past display borders (up to 75% overscroll on each axis,
/// always keeping at least 25% of the remote display in view) so edges like the macOS top menu
/// bar or Dock can be pulled cleanly clear of the iPhone status bar, Dynamic Island, and HUD.
fn sanitize_view_region(x: f32, y: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
    let w = if w.is_finite() { w.clamp(0.08, 1.0) } else { 1.0 };
    let h = if h.is_finite() { h.clamp(0.08, 1.0) } else { 1.0 };
    let min_x = -0.75 * w;
    let max_x = 1.0 - 0.25 * w;
    let min_y = -0.75 * h;
    let max_y = 1.0 - 0.25 * h;
    let x = if x.is_finite() { x.clamp(min_x, max_x) } else { 0.0 };
    let y = if y.is_finite() { y.clamp(min_y, max_y) } else { 0.0 };
    (x, y, w, h)
}

/// Intersects an overscrolled `view_reg` with the physical host display `[0, 1] × [0, 1]` so the
/// host only captures and transmits visible display pixels while the client GPU positions them at
/// the overscrolled viewport coordinates.
fn clamp_region_to_display(reg: (f32, f32, f32, f32)) -> (f32, f32, f32, f32) {
    let x0 = reg.0.clamp(0.0, 1.0);
    let y0 = reg.1.clamp(0.0, 1.0);
    let x1 = (reg.0 + reg.2).clamp(0.0, 1.0);
    let y1 = (reg.1 + reg.3).clamp(0.0, 1.0);
    let w = (x1 - x0).max(0.08);
    let h = (y1 - y0).max(0.08);
    sanitize_region(x0.min(1.0 - w), y0.min(1.0 - h), w, h)
}

/// Computes the screen-space `(ox, oy, rw, rh)` occupied by `view_reg` inside `(vw, vh)` for a
/// remote display of size `(dw, dh)`. Exact for both normal and overscrolled regions.
fn view_fit_rect(
    vw: f32,
    vh: f32,
    dw: f32,
    dh: f32,
    view_reg: (f32, f32, f32, f32),
) -> (f32, f32, f32, f32) {
    fit_rect(
        vw,
        vh,
        view_reg.2.max(0.01) * dw.max(1.0),
        view_reg.3.max(0.01) * dh.max(1.0),
    )
}

/// Maps screen pointer `(px, py)` through `view_reg` into:
/// - `(vx, vy)` normalized position inside `view_reg` (unclamped outside `[0, 1]` when on backdrop),
/// - `(dx, dy)` clamped host display coordinate in `[0.0, 1.0] × [0.0, 1.0]` with 4 dp edge snap
///   at the actual remote display borders.
fn map_pointer_in_view(
    px: f32,
    py: f32,
    vw: f32,
    vh: f32,
    dw: f32,
    dh: f32,
    view_reg: (f32, f32, f32, f32),
) -> ((f32, f32), (f32, f32)) {
    let (ox, oy, rw, rh) = view_fit_rect(vw, vh, dw, dh, view_reg);
    let vx = (px - ox) / rw.max(1.0);
    let vy = (py - oy) / rh.max(1.0);
    let snap_x = (4.0 / rw.max(1.0)) * view_reg.2;
    let snap_y = (4.0 / rh.max(1.0)) * view_reg.3;
    let raw_dx = view_reg.0 + vx * view_reg.2;
    let raw_dy = view_reg.1 + vy * view_reg.3;
    let dx = if raw_dx <= snap_x {
        0.0
    } else if raw_dx >= 1.0 - snap_x {
        1.0
    } else {
        raw_dx.clamp(0.0, 1.0)
    };
    let dy = if raw_dy <= snap_y {
        0.0
    } else if raw_dy >= 1.0 - snap_y {
        1.0
    } else {
        raw_dy.clamp(0.0, 1.0)
    };
    ((vx, vy), (dx, dy))
}

/// Returns true when the live mid-gesture zoom throttle should push a fresh `SetRegion` to the
/// host without waiting for fingers to lift.
fn should_commit_live_zoom(
    last_sent_host: Option<(f32, f32, f32, f32)>,
    last_sent_elapsed: Option<Duration>,
    next_host: (f32, f32, f32, f32),
    interval: Duration,
) -> bool {
    let elapsed_ok = last_sent_elapsed.is_some_and(|e| e >= interval);
    let changed = last_sent_host.is_none_or(|prev| !regions_approx_eq(prev, next_host));
    elapsed_ok && changed
}

/// Computes the remote display cursor position at the center of `view_reg`, clamped onto
/// `[0.0, 1.0] × [0.0, 1.0]` so panning the macOS menu bar or edges into view center places the
/// cursor cleanly on the visible content edge.
fn zoom_center_cursor(view_reg: (f32, f32, f32, f32)) -> (f32, f32) {
    (
        (view_reg.0 + view_reg.2 * 0.5).clamp(0.0, 1.0),
        (view_reg.1 + view_reg.3 * 0.5).clamp(0.0, 1.0),
    )
}

fn sync_cursor_to_zoom_center(
    host: &DeskHostHandle,
    cursor_cell: &std::cell::Cell<(f32, f32)>,
    view_reg: (f32, f32, f32, f32),
) {
    let (nx, ny) = zoom_center_cursor(view_reg);
    let (prev_x, prev_y) = cursor_cell.get();
    cursor_cell.set((nx, ny));
    if (nx - prev_x).abs() > 0.0005 || (ny - prev_y).abs() > 0.0005 {
        host.0.on_input(InputAction::PointerMoveAbs { x: nx, y: ny });
    }
}

/// Adapts an active zoomed/overscrolled `view_reg` when the visible canvas size changes
/// (e.g. when the iPhone software keyboard slides open or closed) so horizontal magnification
/// stays constant — filling 100% of the phone's screen width with zero horizontal shrinkage —
/// while vertical span matches the exact above-keyboard height anchored around `anchor_y`.
fn adapt_region_for_viewport_resize(
    reg: (f32, f32, f32, f32),
    old_vw: f32,
    old_vh: f32,
    new_vw: f32,
    new_vh: f32,
    dw: f32,
    dh: f32,
    anchor_y: f32,
) -> Option<(f32, f32, f32, f32)> {
    if (old_vw - new_vw).abs() < 1.0 && (old_vh - new_vh).abs() < 1.0 {
        return None;
    }
    let is_zoomed = reg.2 < 0.99 || reg.3 < 0.99;
    if !is_zoomed {
        return None;
    }
    let disp_aspect = (dw / dh.max(1.0)).clamp(0.25, 4.0);
    let new_view_aspect = (new_vw / new_vh.max(1.0)).clamp(0.25, 4.0);
    let nw = reg.2.clamp(0.08, 1.0);
    let nh = (nw * (disp_aspect / new_view_aspect)).clamp(0.08, 1.0);
    let focus_y = if anchor_y >= reg.1 && anchor_y <= reg.1 + reg.3 {
        anchor_y
    } else {
        (reg.1 + reg.3 * 0.5).clamp(0.0, 1.0)
    };
    let ny = focus_y - nh * 0.5;
    let next = sanitize_view_region(reg.0, ny, nw, nh);
    (!regions_approx_eq(reg, next)).then_some(next)
}

/// Computes the target stream pixel dimensions `(w_px, h_px)` for `clamp_region_to_display(view_reg)`
/// inside `(canvas_w, canvas_h)` at `density`.
///
/// - On mobile (`is_mobile = true`), requests exact 1:1 physical Retina pixels so narrow phone
///   viewports, overscrolled edges, and above-keyboard slices waste zero bandwidth.
/// - On desktop (`is_mobile = false`), applies 2x chroma-compensated supersampling (with a 2560px
///   unzoomed floor capped at native host display size) so 4:2:0 hardware HEVC/H.264 delivers
///   effective 4:4:4 RGB text sharpness at any window size and avoids encoder teardowns on resize.
fn compute_visible_stream_viewport_px_for_platform(
    canvas_w: f32,
    canvas_h: f32,
    dw: f32,
    dh: f32,
    view_reg: (f32, f32, f32, f32),
    density: f32,
    is_mobile: bool,
) -> (u32, u32) {
    let (_, _, rw_dp, rh_dp) = view_fit_rect(canvas_w, canvas_h, dw, dh, view_reg);
    let host_crop = clamp_region_to_display(view_reg);
    let vis_frac_x = (host_crop.2 / view_reg.2.max(0.01)).clamp(0.1, 1.0);
    let vis_frac_y = (host_crop.3 / view_reg.3.max(0.01)).clamp(0.1, 1.0);
    let d = density.max(1.0);
    let base_w = rw_dp * vis_frac_x * d;
    let base_h = rh_dp * vis_frac_y * d;
    if is_mobile {
        return (
            base_w.round().max(180.0) as u32,
            base_h.round().max(180.0) as u32,
        );
    }
    let unzoomed = host_crop.0 <= 0.002
        && host_crop.1 <= 0.002
        && host_crop.2 >= 0.996
        && host_crop.3 >= 0.996;
    let mut target_w = base_w * 2.0;
    let mut target_h = base_h * 2.0;
    if unzoomed && dw > 1.0 && dh > 1.0 {
        let min_w = dw.min(2560.0);
        if target_w < min_w {
            let s = min_w / target_w.max(1.0);
            target_w *= s;
            target_h *= s;
        }
        if target_w >= dw * 0.78 || target_h >= dh * 0.78 {
            target_w = dw;
            target_h = dh;
        } else {
            let cap = (dw / target_w.max(1.0)).min(dh / target_h.max(1.0)).min(1.0);
            target_w *= cap;
            target_h *= cap;
        }
    }
    (
        target_w.round().max(180.0) as u32,
        target_h.round().max(180.0) as u32,
    )
}

fn compute_visible_stream_viewport_px(
    canvas_w: f32,
    canvas_h: f32,
    dw: f32,
    dh: f32,
    view_reg: (f32, f32, f32, f32),
    density: f32,
) -> (u32, u32) {
    compute_visible_stream_viewport_px_for_platform(
        canvas_w,
        canvas_h,
        dw,
        dh,
        view_reg,
        density,
        cfg!(any(target_os = "ios", target_os = "android")),
    )
}

/// Sends the exact visible physical viewport pixels BEFORE `SetRegion` so the host applies both
/// in a single reconfiguration and encodes ONLY what the user sees at exact 1:1 resolution.
fn commit_visible_region_to_host(
    host: &DeskHostHandle,
    canvas_w: f32,
    canvas_h: f32,
    dw: f32,
    dh: f32,
    view_reg: (f32, f32, f32, f32),
    density: f32,
) -> (f32, f32, f32, f32) {
    let (vis_w, vis_h) =
        compute_visible_stream_viewport_px(canvas_w, canvas_h, dw, dh, view_reg, density);
    host.0.on_viewport_size(vis_w, vis_h);
    let host_crop = clamp_region_to_display(view_reg);
    host.0
        .on_set_region(host_crop.0, host_crop.1, host_crop.2, host_crop.3);
    host_crop
}

/// Auto-pans a zoomed/overscrolled viewport when the remote cursor approaches an edge, reserving
/// `top_clear_dp` at the top of the screen so pushing the cursor to the macOS menu bar (`ny = 0`)
/// pulls it cleanly below the iPhone status bar and CranDesk HUD controls.
fn auto_pan_region_for_cursor(
    reg: (f32, f32, f32, f32),
    nx: f32,
    ny: f32,
    oy: f32,
    rh_px: f32,
    top_clear_dp: f32,
) -> (f32, f32, f32, f32) {
    let mut rx = reg.0;
    let mut ry = reg.1;
    if nx < rx {
        rx = nx;
    } else if nx > rx + reg.2 {
        rx = nx - reg.2;
    }
    let top_margin_y = ((top_clear_dp - oy).max(0.0) / rh_px.max(1.0)).min(0.45) * reg.3;
    if ny < ry + top_margin_y {
        ry = ny - top_margin_y;
    } else if ny > ry + reg.3 {
        ry = ny - reg.3;
    }
    sanitize_view_region(rx, ry, reg.2, reg.3)
}

fn regions_approx_eq(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    (a.0 - b.0).abs() < 0.0025
        && (a.1 - b.1).abs() < 0.0025
        && (a.2 - b.2).abs() < 0.0025
        && (a.3 - b.3).abs() < 0.0025
}

/// Computes the interactive remote canvas `(width, height)` positioned cleanly on top of the
/// on-screen software keyboard (`ime_bottom` in logical `dp`), while keeping at least `140 dp`
/// of usable canvas height even on compact landscape screens.
fn compute_canvas_size_above_keyboard(full_w: f32, full_h: f32, ime_bottom: f32) -> (f32, f32) {
    let w = full_w.max(1.0);
    let h = full_h.max(1.0);
    let max_inset = (h - 140.0).max(0.0);
    let inset = if ime_bottom.is_finite() {
        ime_bottom.clamp(0.0, max_inset)
    } else {
        0.0
    };
    (w, (h - inset).max(1.0))
}

/// Resolves the draw-time [`GraphicsLayer`] for the video surface, holding the smooth local zoom
/// preview relative to the *actually presented* `stream_reg` until the host's cropped frame
/// catches up (returning identity once `stream_reg ≈ preview_reg`).
fn resolve_zoom_preview_layer(
    vw: f32,
    vh: f32,
    stream_fw: f32,
    stream_fh: f32,
    stream_reg: (f32, f32, f32, f32),
    preview_reg: Option<(f32, f32, f32, f32)>,
) -> GraphicsLayer {
    let Some(pr) = preview_reg else {
        return GraphicsLayer::default();
    };
    if regions_approx_eq(stream_reg, pr) {
        return GraphicsLayer::default();
    }
    compute_zoom_preview_layer(vw, vh, stream_fw, stream_fh, stream_reg, pr)
}

/// Zooms `region` around normalized anchor `(ax, ay)` inside the current region by `factor`,
/// expanding the crop aspect ratio to fill the viewport (`view_aspect`) at 1:1 square pixels
/// relative to `disp_aspect` (eliminating letterbox bars when zooming on portrait/wide phones).
fn zoom_region_fill(
    reg: (f32, f32, f32, f32),
    ax: f32,
    ay: f32,
    factor: f32,
    disp_aspect: f32,
    view_aspect: f32,
) -> (f32, f32, f32, f32) {
    let (rx, ry, rw, rh) = reg;
    let factor = factor.clamp(0.25, 4.0);
    let disp_aspect = disp_aspect.clamp(0.25, 4.0);
    let view_aspect = view_aspect.clamp(0.25, 4.0);
    let anchor_x = rx + ax.clamp(-0.5, 1.5) * rw;
    let anchor_y = ry + ay.clamp(-0.5, 1.5) * rh;
    let (nw, nh) = if view_aspect < disp_aspect {
        let cur_z = (1.0 / rw.max(0.08)).max(1.0);
        let next_z = (cur_z * factor).clamp(1.0, 12.5);
        let nw = (1.0 / next_z).clamp(0.08, 1.0);
        let nh = (nw * (disp_aspect / view_aspect)).clamp(0.08, 1.0);
        (nw, nh)
    } else {
        let cur_z = (1.0 / rh.max(0.08)).max(1.0);
        let next_z = (cur_z * factor).clamp(1.0, 12.5);
        let nh = (1.0 / next_z).clamp(0.08, 1.0);
        let nw = (nh * (view_aspect / disp_aspect)).clamp(0.08, 1.0);
        (nw, nh)
    };
    // Pinching all the way back out to 1.0x re-centers cleanly to full display.
    if factor < 1.0 && nw >= 0.995 && nh >= 0.995 {
        return (0.0, 0.0, 1.0, 1.0);
    }
    let nx = anchor_x - ax.clamp(-0.5, 1.5) * nw;
    let ny = anchor_y - ay.clamp(-0.5, 1.5) * nh;
    sanitize_view_region(nx, ny, nw, nh)
}

/// Expands a user-drawn ROI rectangle to match `view_aspect` at 1:1 square pixels so the zoomed
/// selection fills the full phone/window screen without letterboxing.
fn expand_box_to_viewport(
    rx: f32,
    ry: f32,
    rw: f32,
    rh: f32,
    disp_aspect: f32,
    view_aspect: f32,
) -> (f32, f32, f32, f32) {
    let disp_aspect = disp_aspect.clamp(0.25, 4.0);
    let view_aspect = view_aspect.clamp(0.25, 4.0);
    let cx = rx + rw * 0.5;
    let cy = ry + rh * 0.5;
    let cur_aspect = (rw * disp_aspect) / rh.max(0.001);
    let (nw, nh) = if cur_aspect > view_aspect {
        // Wider than viewport: grow height to fill full phone height.
        let nh = ((rw * disp_aspect) / view_aspect).clamp(0.08, 1.0);
        (rw.clamp(0.08, 1.0), nh)
    } else {
        // Taller than viewport: grow width to fill full viewport width.
        let nw = ((rh * view_aspect) / disp_aspect).clamp(0.08, 1.0);
        (nw, rh.clamp(0.08, 1.0))
    };
    sanitize_region(cx - nw * 0.5, cy - nh * 0.5, nw, nh)
}

/// Computes a zero-reopen GPU [`GraphicsLayer`] transform that smoothly previews `preview_reg`
/// over the host's currently streaming `host_reg` video frame during an active pinch or trackpad
/// zoom gesture — eliminating the 7-10×/sec `VTCompressionSession` + `VideoDecoder` reopen storm.
fn compute_zoom_preview_layer(
    vw: f32,
    vh: f32,
    fw: f32,
    fh: f32,
    host_reg: (f32, f32, f32, f32),
    preview_reg: (f32, f32, f32, f32),
) -> GraphicsLayer {
    let (ox, oy, rw, rh) = fit_rect(vw, vh, fw, fh);
    let hw = host_reg.2.max(0.001);
    let hh = host_reg.3.max(0.001);
    let u0 = (preview_reg.0 - host_reg.0) / hw;
    let v0 = (preview_reg.1 - host_reg.1) / hh;
    let uw = (preview_reg.2 / hw).max(0.01);
    let vh_n = (preview_reg.3 / hh).max(0.01);
    let sx = vw / (uw * rw).max(1.0);
    let sy = vh / (vh_n * rh).max(1.0);
    let scale = sx.min(sy).clamp(0.10, 16.0);
    let src_cx = ox + (u0 + uw * 0.5) * rw;
    let src_cy = oy + (v0 + vh_n * 0.5) * rh;
    let tx = (vw * 0.5 - src_cx) * scale;
    let ty = (vh * 0.5 - src_cy) * scale;
    GraphicsLayer {
        scale,
        translation_x: tx,
        translation_y: ty,
        transform_origin: TransformOrigin::CENTER,
        ..GraphicsLayer::default()
    }
}

/// Pans `region` so content follows a drag delta `(dvx, dvy)` in normalized viewport units,
/// allowing overscroll past display borders so top/bottom/corner bars can be moved into clear view.
fn pan_region(reg: (f32, f32, f32, f32), dvx: f32, dvy: f32) -> (f32, f32, f32, f32) {
    let (rx, ry, rw, rh) = reg;
    sanitize_view_region(rx - dvx * rw, ry - dvy * rh, rw, rh)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TwoFingerMode {
    #[default]
    Undecided,
    Scroll,
    Pinch,
}

/// Classifies a 2-finger touch gesture into `Pinch` vs parallel `Scroll` based solely on
/// two-finger spread change vs midpoint travel since both fingers landed (never polluted by
/// slight 1-finger movement before finger #2 touched down), and allows upgrading from `Scroll`
/// to `Pinch` if the user intentionally spreads/pinches fingers.
fn classify_two_finger(
    current: TwoFingerMode,
    init_dist: f32,
    dist: f32,
    init_mid: Point,
    mid: Point,
) -> TwoFingerMode {
    let init_d = init_dist.max(1.0);
    let pinch_delta = (dist - init_d).abs();
    let pinch_ratio = (dist / init_d - 1.0).abs();
    let mid_total = (mid.x - init_mid.x).hypot(mid.y - init_mid.y);
    match current {
        TwoFingerMode::Pinch => TwoFingerMode::Pinch,
        TwoFingerMode::Scroll => {
            if pinch_delta >= 26.0 && pinch_ratio >= 0.14 {
                TwoFingerMode::Pinch
            } else {
                TwoFingerMode::Scroll
            }
        }
        TwoFingerMode::Undecided => {
            if (pinch_delta >= 10.0 || pinch_ratio >= 0.06) && pinch_delta >= mid_total * 0.40 {
                TwoFingerMode::Pinch
            } else if mid_total >= 14.0 && pinch_delta < 8.0 && pinch_ratio < 0.05 {
                TwoFingerMode::Scroll
            } else {
                TwoFingerMode::Undecided
            }
        }
    }
}

/// Smooth MacBook-style trackpad cursor gain for phone touch:
/// `0.75x -> 1.0x` for slow/normal finger motion (never faster/bigger than finger travel),
/// ramping gently up to `1.35x` only on fast cross-screen flicks.
fn trackpad_gain(speed_dp: f32) -> f32 {
    if speed_dp <= 12.0 {
        0.75 + (speed_dp / 12.0) * 0.25
    } else {
        1.0 + ((speed_dp - 12.0) / 45.0).min(0.35)
    }
}

#[derive(Default)]
struct GestureState {
    /// Active touch contacts: `id -> (down_pos, current_pos, down_instant, moved)`.
    touches: std::collections::HashMap<PointerId, (Point, Point, std::time::Instant, bool)>,
    /// Maximum simultaneous touch contacts in the current touch sequence (reset when all lift).
    max_touches: usize,
    gesture_start: Option<std::time::Instant>,
    gesture_moved: bool,
    /// Two-finger gesture classifier (parallel scroll vs pinch-zoom + anchor pan).
    two_mode: TwoFingerMode,
    pinch_init_dist: Option<f32>,
    pinch_prev_dist: Option<f32>,
    two_init_mid: Option<Point>,
    multi_prev_mid: Option<Point>,
    scroll_accum: (f32, f32),
    /// Three-finger swipe state (pan zoomed view, or macOS Spaces/Mission Control at 1.0x).
    three_start_mid: Option<Point>,
    three_fired_shortcut: bool,
    /// Mouse drag anchor for `ZoomArea` box-select or `Pan` / middle-drag pan.
    drag_start: Option<Point>,
    drag_last: Option<Point>,
    middle_panning: bool,
    /// Mobile MacBook-style tap + tap-hold + slide left-button drag lock.
    last_tap_up: Option<std::time::Instant>,
    pending_drag: bool,
    dragging_left: bool,
    /// Pending live ROI from an active 2-finger pinch (progressively committed mid-pinch and
    /// finalized when fingers lift).
    pinch_pending_region: Option<(f32, f32, f32, f32)>,
    /// Last clamped host crop sent during an active pinch/trackpad zoom + timestamp for 150 ms
    /// live streaming without waiting for finger release.
    live_zoom_sent_host: Option<(f32, f32, f32, f32)>,
    live_zoom_sent_at: Option<std::time::Instant>,
}

fn ui_mods_to_desk(m: cranpose_ui::Modifiers) -> u8 {
    let mut out = 0u8;
    if m.shift {
        out |= mods::SHIFT;
    }
    if m.ctrl {
        out |= mods::CTRL;
    }
    if m.alt {
        out |= mods::ALT;
    }
    if m.meta {
        out |= mods::META;
    }
    out
}

fn desk_mod_bit(k: DeskKey) -> Option<u8> {
    Some(match k {
        DeskKey::ShiftLeft | DeskKey::ShiftRight => mods::SHIFT,
        DeskKey::ControlLeft | DeskKey::ControlRight => mods::CTRL,
        DeskKey::AltLeft | DeskKey::AltRight => mods::ALT,
        DeskKey::MetaLeft | DeskKey::MetaRight => mods::META,
        _ => return None,
    })
}

fn release_stale_mods(host: &DeskHostHandle, sent_mods: &std::cell::Cell<u8>, actual: u8) {
    let stale = sent_mods.get() & !actual;
    if stale != 0 {
        sent_mods.set(actual);
        for (bit, key) in [
            (mods::SHIFT, DeskKey::ShiftLeft),
            (mods::CTRL, DeskKey::ControlLeft),
            (mods::ALT, DeskKey::AltLeft),
            (mods::META, DeskKey::MetaLeft),
        ] {
            if stale & bit != 0 {
                host.0.on_input(InputAction::Key {
                    key,
                    pressed: false,
                    modifiers: actual,
                });
            }
        }
    }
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

const SOFT_KBD_SENTINEL_COUNT: usize = 16;

fn soft_kbd_seed() -> String {
    "\u{200B}".repeat(SOFT_KBD_SENTINEL_COUNT)
}

/// Computes `(backspaces, inserted)` between two snapshots of the mobile software keyboard
/// bridge field using a longest-common-prefix Unicode scalar diff.
///
/// Keeping a rolling sentinel prefix instead of resetting the text field on every keystroke
/// avoids triggering Android's `InputMethodManager.restartInput()` and iOS `textDidChange`
/// resets on every tap, while still supporting consecutive Backspaces, glide/swipe typing,
/// voice dictation, and IME word replacements.
fn diff_soft_kbd(prev: &str, next: &str) -> (usize, String) {
    let prev_chars: Vec<char> = prev.chars().collect();
    let next_chars: Vec<char> = next.chars().collect();
    let lcp = prev_chars
        .iter()
        .zip(next_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let backspaces = prev_chars.len().saturating_sub(lcp);
    let inserted: String = next_chars[lcp..]
        .iter()
        .copied()
        .filter(|&c| c != '\u{200B}')
        .collect();
    (backspaces, inserted)
}

fn emit_soft_kbd_delta(host: &DeskHostHandle, backspaces: usize, inserted: &str) {
    for _ in 0..backspaces {
        host.0.on_input(InputAction::Key {
            key: DeskKey::Backspace,
            pressed: true,
            modifiers: 0,
        });
        host.0.on_input(InputAction::Key {
            key: DeskKey::Backspace,
            pressed: false,
            modifiers: 0,
        });
    }
    if inserted.is_empty() {
        return;
    }
    let mut run = String::new();
    let mut chars = inserted.chars().peekable();
    let flush_run = |buf: &mut String| {
        if !buf.is_empty() {
            host.0.on_input(InputAction::Text {
                text: std::mem::take(buf),
            });
        }
    };
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                flush_run(&mut run);
                host.0.on_input(InputAction::Key {
                    key: DeskKey::Enter,
                    pressed: true,
                    modifiers: 0,
                });
                host.0.on_input(InputAction::Key {
                    key: DeskKey::Enter,
                    pressed: false,
                    modifiers: 0,
                });
            }
            '\n' => {
                flush_run(&mut run);
                host.0.on_input(InputAction::Key {
                    key: DeskKey::Enter,
                    pressed: true,
                    modifiers: 0,
                });
                host.0.on_input(InputAction::Key {
                    key: DeskKey::Enter,
                    pressed: false,
                    modifiers: 0,
                });
            }
            '\t' => {
                flush_run(&mut run);
                host.0.on_input(InputAction::Key {
                    key: DeskKey::Tab,
                    pressed: true,
                    modifiers: 0,
                });
                host.0.on_input(InputAction::Key {
                    key: DeskKey::Tab,
                    pressed: false,
                    modifiers: 0,
                });
            }
            other => run.push(other),
        }
    }
    flush_run(&mut run);
}

#[composable]
pub fn CranDeskApp(host: DeskHostHandle) {
    let tick = rememberMutableStateOf(|| 0u64);
    let hud_visible = rememberMutableStateOf(|| true);
    let state = host.0.state();
    let active = state.connected_name.is_some();

    let tick_set = tick.clone();
    let host_poll = host.clone();
    LaunchedEffect(active, move |_| async move {
        let interval = if active {
            Duration::from_millis(8)
        } else {
            Duration::from_millis(250)
        };
        let mut last_epoch = host_poll.0.ui_epoch();
        loop {
            delay(interval).await;
            let ep = host_poll.0.ui_epoch();
            // Only recompose when UI-visible state actually changed (PlayerSurfaceIntake
            // renders hardware video frames on its own without full-tree recomposition!).
            if ep == 0 || ep != last_epoch {
                last_epoch = ep;
                tick_set.set(tick_set.get().wrapping_add(1));
            }
        }
    });
    let _ = tick.get();
    if let Some(clip) = host.0.take_received_clipboard() {
        ClipboardManager::default().set_text(&clip);
    }

    let manual_addr = remember(|| TextFieldState::new("")).with(Clone::clone);
    let bg = Color::rgba(0.047, 0.055, 0.075, 1.0);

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
fn SectionLabel(title: String, hint: Option<String>) {
    let text_dim = Color::rgba(0.54, 0.60, 0.70, 1.0);
    let text_subtle = Color::rgba(0.38, 0.44, 0.54, 1.0);
    Row(
        Modifier::empty().fill_max_width().padding_each(2.0, 4.0, 2.0, 0.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            Text(
                title.clone(),
                Modifier::empty(),
                text_style(11.0, text_dim, true),
            );
            if let Some(h) = hint.clone() {
                Text(h, Modifier::empty(), text_style(11.0, text_subtle, false));
            }
        },
    );
}

#[composable]
fn LobbyScreen(host: DeskHostHandle, state: DeskUiState, manual_addr: TextFieldState) {
    let bg = Color::rgba(0.047, 0.055, 0.075, 1.0);
    let header_bg = Color::rgba(0.062, 0.073, 0.098, 1.0);
    let card_bg = Color::rgba(0.088, 0.100, 0.132, 1.0);
    let well_bg = Color::rgba(0.055, 0.064, 0.088, 1.0);
    let border_col = Color::rgba(0.18, 0.21, 0.28, 0.90);
    let accent = Color::rgba(0.22, 0.58, 1.0, 1.0);
    let green = Color::rgba(0.16, 0.78, 0.45, 1.0);
    let green_soft = Color::rgba(0.09, 0.23, 0.16, 1.0);
    let green_border = Color::rgba(0.18, 0.68, 0.40, 0.55);
    let cyan = Color::rgba(0.26, 0.78, 0.96, 1.0);
    let amber = Color::rgba(0.95, 0.68, 0.18, 1.0);
    let amber_soft = Color::rgba(0.22, 0.16, 0.07, 1.0);
    let amber_border = Color::rgba(0.90, 0.64, 0.18, 0.55);
    let red_soft = Color::rgba(0.32, 0.12, 0.14, 1.0);
    let red_border = Color::rgba(0.72, 0.24, 0.26, 0.55);
    let text_primary = Color::rgba(0.96, 0.97, 1.0, 1.0);
    let muted = Color::rgba(0.58, 0.64, 0.74, 1.0);
    let dim = Color::rgba(0.42, 0.48, 0.58, 1.0);
    let pill_bg = Color::rgba(0.14, 0.165, 0.215, 1.0);

    let safe_top = local_safe_area_insets().current().top.max(state.safe_top_dp);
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

    Column(
        Modifier::empty().fill_max_size().background(bg),
        ColumnSpec::new()
            .vertical_arrangement(LinearArrangement::Start)
            .horizontal_alignment(HorizontalAlignment::Start),
        move || {
            // Pinned top header bar (stays reachable while scrolling long peer lists)
            Column(
                Modifier::empty()
                    .fill_max_width()
                    .background(header_bg)
                    .padding_each(20.0, 14.0 + safe_top, 20.0, 14.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(10.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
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
                            Modifier::empty().fill_max_width(),
                            RowSpec::new()
                                .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                                .vertical_alignment(VerticalAlignment::CenterVertically),
                            {
                                let host = host.clone();
                                let name = name.clone();
                                let ip = ip.clone();
                                move || {
                                    // Brand & device identity
                                    Row(
                                        Modifier::empty().weight(1.0),
                                        RowSpec::new()
                                            .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                                            .vertical_alignment(VerticalAlignment::CenterVertically),
                                        {
                                            let name = name.clone();
                                            let ip = ip.clone();
                                            move || {
                                                Box(
                                                    Modifier::empty()
                                                        .size(Size::new(10.0, 10.0))
                                                        .background(if running { green } else { dim })
                                                        .rounded_corners(5.0),
                                                    BoxSpec::new().content_alignment(Alignment::CENTER),
                                                    || {},
                                                );
                                                Column(
                                                    Modifier::empty(),
                                                    ColumnSpec::new()
                                                        .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                                                        .horizontal_alignment(HorizontalAlignment::Start),
                                                    {
                                                        let name = name.clone();
                                                        let ip = ip.clone();
                                                        move || {
                                                            Text(
                                                                "CranDesk",
                                                                Modifier::empty(),
                                                                text_style(20.0, text_primary, true),
                                                            );
                                                            let addr_sub = if ip.is_empty() {
                                                                format!("{name}  •  :{port}")
                                                            } else {
                                                                format!("{name}  •  {ip}:{port}")
                                                            };
                                                            Text(
                                                                addr_sub,
                                                                Modifier::empty(),
                                                                text_style(12.0, muted, false),
                                                            );
                                                        }
                                                    },
                                                );
                                            }
                                        },
                                    );

                                    // Header action pills
                                    Row(
                                        Modifier::empty(),
                                        RowSpec::new()
                                            .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                                            .vertical_alignment(VerticalAlignment::CenterVertically),
                                        {
                                            let host = host.clone();
                                            move || {
                                                let share_label = if running { "Sharing" } else { "Share" };
                                                Box(
                                                    Modifier::empty()
                                                        .background(if running { green_soft } else { pill_bg })
                                                        .border(
                                                            1.0,
                                                            if running { green_border } else { border_col },
                                                            RoundedCornerShape::uniform(9.0),
                                                        )
                                                        .rounded_corners(9.0)
                                                        .padding_symmetric(12.0, 7.0)
                                                        .clickable({
                                                            let h = host.clone();
                                                            move |_pt| h.0.on_toggle_host()
                                                        }),
                                                    BoxSpec::new().content_alignment(Alignment::CENTER),
                                                    move || {
                                                        Text(
                                                            share_label,
                                                            Modifier::empty(),
                                                            text_style(
                                                                12.0,
                                                                if running { green } else { text_primary },
                                                                true,
                                                            ),
                                                        );
                                                    },
                                                );
                                                if autostart_supported {
                                                    let auto_label = if autostart_enabled {
                                                        "Autostart: ON"
                                                    } else {
                                                        "Autostart"
                                                    };
                                                    Box(
                                                        Modifier::empty()
                                                            .background(if autostart_enabled {
                                                                Color::rgba(0.11, 0.22, 0.38, 1.0)
                                                            } else {
                                                                pill_bg
                                                            })
                                                            .border(
                                                                1.0,
                                                                if autostart_enabled {
                                                                    Color::rgba(0.24, 0.60, 1.0, 0.55)
                                                                } else {
                                                                    border_col
                                                                },
                                                                RoundedCornerShape::uniform(9.0),
                                                            )
                                                            .rounded_corners(9.0)
                                                            .padding_symmetric(11.0, 7.0)
                                                            .clickable({
                                                                let h = host.clone();
                                                                move |_pt| h.0.on_toggle_autostart()
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        move || {
                                                            Text(
                                                                auto_label,
                                                                Modifier::empty(),
                                                                text_style(
                                                                    12.0,
                                                                    if autostart_enabled { cyan } else { muted },
                                                                    autostart_enabled,
                                                                ),
                                                            );
                                                        },
                                                    );
                                                }
                                                Box(
                                                    Modifier::empty()
                                                        .background(pill_bg)
                                                        .border(
                                                            1.0,
                                                            border_col,
                                                            RoundedCornerShape::uniform(9.0),
                                                        )
                                                        .rounded_corners(9.0)
                                                        .padding_symmetric(12.0, 7.0)
                                                        .clickable({
                                                            let h = host.clone();
                                                            move |_pt| h.0.on_refresh_peers()
                                                        }),
                                                    BoxSpec::new().content_alignment(Alignment::CENTER),
                                                    move || {
                                                        Text(
                                                            "Scan",
                                                            Modifier::empty(),
                                                            text_style(12.0, text_primary, false),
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

            // Hairline divider under pinned header
            Box(
                Modifier::empty()
                    .fill_max_width()
                    .height(1.0)
                    .background(border_col),
                BoxSpec::default(),
                || {},
            );

            // Scrollable main content + trailing draggable scrollbar
            Box(
                Modifier::empty().fill_max_width().weight(1.0),
                BoxSpec::new().content_alignment(Alignment::TOP_START),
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
                                .padding_each(20.0, 16.0, 24.0, 28.0),
                            ColumnSpec::new()
                                .vertical_arrangement(LinearArrangement::spaced_by(14.0))
                                .horizontal_alignment(HorizontalAlignment::Start),
                            {
                                let host = host.clone();
                                let state = state.clone();
                                let manual_addr = manual_addr.clone();
                                let submit_action = submit_action.clone();
                                move || {
                                    // 1. Pending first-time connection approvals
                                    if !state.pending_approvals.is_empty() {
                                        for req in state.pending_approvals.iter().cloned() {
                                            ApprovalBanner(host.clone(), req);
                                        }
                                    }

                                    // 2. Quick Connect card (Enter submits, placeholder hint)
                                    Row(
                                        Modifier::empty()
                                            .fill_max_width()
                                            .background(card_bg)
                                            .border(1.0, border_col, RoundedCornerShape::uniform(12.0))
                                            .rounded_corners(12.0)
                                            .padding(10.0),
                                        RowSpec::new()
                                            .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                                            .vertical_alignment(VerticalAlignment::CenterVertically),
                                        {
                                            let host = host.clone();
                                            let addr_state = manual_addr.clone();
                                            let submit_action = submit_action.clone();
                                            move || {
                                                let empty_now = addr_state.text().is_empty();
                                                BasicTextFieldDecorated(
                                                    addr_state.clone(),
                                                    Modifier::empty()
                                                        .weight(1.0)
                                                        .background(well_bg)
                                                        .border(
                                                            1.0,
                                                            border_col,
                                                            RoundedCornerShape::uniform(8.0),
                                                        )
                                                        .rounded_corners(8.0)
                                                        .padding_symmetric(12.0, 9.0),
                                                    BasicTextFieldOptions {
                                                        text_style: text_style(13.0, text_primary, false),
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
                                                                        "Enter LAN IP, Tailscale IP, or host:port...",
                                                                        Modifier::empty(),
                                                                        text_style(13.0, dim, false),
                                                                    );
                                                                }
                                                                let _ = scope.inner_text_field();
                                                            },
                                                        );
                                                    },
                                                );
                                                Box(
                                                    Modifier::empty()
                                                        .background(accent)
                                                        .rounded_corners(8.0)
                                                        .padding_symmetric(18.0, 9.0)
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

                                    // 3. Inline status bar
                                    if !state.status_line.is_empty() {
                                        let is_warn = state.status_line.contains("Waiting for approval")
                                            || state.status_line.contains("failed")
                                            || state.status_line.contains("Cannot connect")
                                            || state.status_line.contains("not installed")
                                            || state.status_line.contains("did not");
                                        let dot_col = if is_warn { amber } else { cyan };
                                        Row(
                                            Modifier::empty()
                                                .fill_max_width()
                                                .background(if is_warn { amber_soft } else { well_bg })
                                                .border(
                                                    1.0,
                                                    if is_warn { amber_border } else { border_col },
                                                    RoundedCornerShape::uniform(9.0),
                                                )
                                                .rounded_corners(9.0)
                                                .padding_symmetric(12.0, 8.0),
                                            RowSpec::new()
                                                .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
                                                .vertical_alignment(VerticalAlignment::CenterVertically),
                                            {
                                                let line = state.status_line.clone();
                                                move || {
                                                    Box(
                                                        Modifier::empty()
                                                            .size(Size::new(7.0, 7.0))
                                                            .background(dot_col)
                                                            .rounded_corners(4.0),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {},
                                                    );
                                                    Text(
                                                        line.clone(),
                                                        Modifier::empty().weight(1.0),
                                                        text_style(
                                                            12.0,
                                                            if is_warn { amber } else { muted },
                                                            is_warn,
                                                        ),
                                                    );
                                                }
                                            },
                                        );
                                    }

                                    // 4A. Android Remote Control & iOS BT HID Bridge cards
                                    if let Some(a11y_ready) = state.android_control_ready {
                                        Row(
                                            Modifier::empty()
                                                .fill_max_width()
                                                .background(if a11y_ready { green_soft } else { amber_soft })
                                                .border(
                                                    1.0,
                                                    if a11y_ready { green_border } else { amber_border },
                                                    RoundedCornerShape::uniform(12.0),
                                                )
                                                .rounded_corners(12.0)
                                                .padding(12.0),
                                            RowSpec::new()
                                                .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                                                .vertical_alignment(VerticalAlignment::CenterVertically),
                                            {
                                                let h = host.clone();
                                                move || {
                                                    Column(
                                                        Modifier::empty().weight(1.0),
                                                        ColumnSpec::new()
                                                            .vertical_arrangement(LinearArrangement::spaced_by(3.0))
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
                                                                    if a11y_ready { green } else { amber },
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
                                                                text_style(11.0, muted, false),
                                                            );
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(if a11y_ready { pill_bg } else { amber })
                                                            .border(
                                                                1.0,
                                                                if a11y_ready { border_col } else { amber },
                                                                RoundedCornerShape::uniform(8.0),
                                                            )
                                                            .rounded_corners(8.0)
                                                            .padding_symmetric(12.0, 7.0)
                                                            .clickable({
                                                                let h_click = h.clone();
                                                                move |_pt| {
                                                                    h_click
                                                                        .0
                                                                        .on_open_android_control_settings()
                                                                }
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        move || {
                                                            Text(
                                                                if a11y_ready { "Settings" } else { "Enable Control" },
                                                                Modifier::empty(),
                                                                text_style(
                                                                    12.0,
                                                                    if a11y_ready {
                                                                        text_primary
                                                                    } else {
                                                                        Color::rgba(0.06, 0.06, 0.08, 1.0)
                                                                    },
                                                                    true,
                                                                ),
                                                            );
                                                        },
                                                    );
                                                }
                                            },
                                        );
                                    }

                                    if let Some(bt_active) = state.android_bt_hid_running {
                                        Row(
                                            Modifier::empty()
                                                .fill_max_width()
                                                .background(if bt_active { green_soft } else { card_bg })
                                                .border(
                                                    1.0,
                                                    if bt_active { green_border } else { border_col },
                                                    RoundedCornerShape::uniform(12.0),
                                                )
                                                .rounded_corners(12.0)
                                                .padding(12.0),
                                            RowSpec::new()
                                                .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                                                .vertical_alignment(VerticalAlignment::CenterVertically),
                                            {
                                                let h = host.clone();
                                                move || {
                                                    Column(
                                                        Modifier::empty().weight(1.0),
                                                        ColumnSpec::new()
                                                            .vertical_arrangement(LinearArrangement::spaced_by(3.0))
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
                                                                    if bt_active { green } else { text_primary },
                                                                    true,
                                                                ),
                                                            );
                                                            Text(
                                                                if bt_active {
                                                                    "Listening on UDP :9971 — pair this phone in iPhone Settings -> Bluetooth & enable AssistiveTouch."
                                                                } else {
                                                                    "Relay desktop mouse & keyboard to your iPhone over Bluetooth HID with zero root or dongle."
                                                                },
                                                                Modifier::empty(),
                                                                text_style(11.0, muted, false),
                                                            );
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(if bt_active { red_soft } else { accent })
                                                            .border(
                                                                1.0,
                                                                if bt_active { red_border } else { accent },
                                                                RoundedCornerShape::uniform(8.0),
                                                            )
                                                            .rounded_corners(8.0)
                                                            .padding_symmetric(12.0, 7.0)
                                                            .clickable({
                                                                let h_click = h.clone();
                                                                move |_pt| {
                                                                    h_click.0.on_toggle_android_bt_hid()
                                                                }
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        move || {
                                                            Text(
                                                                if bt_active { "Stop Bridge" } else { "Start BT HID" },
                                                                Modifier::empty(),
                                                                text_style(12.0, Color::WHITE, true),
                                                            );
                                                        },
                                                    );
                                                }
                                            },
                                        );
                                    }

                                    // 4B. iOS Remote Control (Bluetooth HID) live status card
                                    if state.is_ios {
                                        let bridge_addr = state.ios_hid_bridge.clone();
                                        let ready = bridge_addr.is_some();
                                        Row(
                                            Modifier::empty()
                                                .fill_max_width()
                                                .background(if ready { green_soft } else { card_bg })
                                                .border(
                                                    1.0,
                                                    if ready { green_border } else { border_col },
                                                    RoundedCornerShape::uniform(12.0),
                                                )
                                                .rounded_corners(12.0)
                                                .padding(12.0),
                                            RowSpec::new()
                                                .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                                                .vertical_alignment(VerticalAlignment::CenterVertically),
                                            {
                                                let h = host.clone();
                                                let bridge_addr = bridge_addr.clone();
                                                move || {
                                                    Column(
                                                        Modifier::empty().weight(1.0),
                                                        ColumnSpec::new()
                                                            .vertical_arrangement(LinearArrangement::spaced_by(3.0))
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
                                                                        if ready { green } else { text_primary },
                                                                        true,
                                                                    ),
                                                                );
                                                                let desc = match bridge_addr.as_deref() {
                                                                    Some(addr) => format!(
                                                                        "Bridge found at {addr}. Ensure Bluetooth is paired & AssistiveTouch is ON."
                                                                    ),
                                                                    None => "Screen share works now. For mouse/keyboard control, enable 'Start BT HID' on an Android phone on this Wi-Fi (or run crandesk-bt-hid on Linux), pair in Bluetooth, and turn on AssistiveTouch.".to_owned(),
                                                                };
                                                                Text(
                                                                    desc,
                                                                    Modifier::empty(),
                                                                    text_style(11.0, muted, false),
                                                                );
                                                            }
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(pill_bg)
                                                            .border(1.0, border_col, RoundedCornerShape::uniform(8.0))
                                                            .rounded_corners(8.0)
                                                            .padding_symmetric(10.0, 7.0)
                                                            .clickable({
                                                                let h_click = h.clone();
                                                                move |_pt| h_click.0.on_refresh_peers()
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        move || {
                                                            Text(
                                                                "Probe",
                                                                Modifier::empty(),
                                                                text_style(12.0, text_primary, false),
                                                            );
                                                        },
                                                    );
                                                }
                                            },
                                        );
                                    }

                                    // 5. Online LAN / Tailscale Peers
                                    let online_peers: Vec<PeerCard> =
                                        state.peers.iter().filter(|p| p.online).cloned().collect();
                                    let saved_peers: Vec<PeerCard> =
                                        state.peers.iter().filter(|p| !p.online).cloned().collect();

                                    SectionLabel(
                                        format!("ONLINE PEERS ({})", online_peers.len()),
                                        Some("LAN & Tailscale".into()),
                                    );

                                    if online_peers.is_empty() {
                                        Box(
                                            Modifier::empty()
                                                .fill_max_width()
                                                .background(card_bg)
                                                .border(1.0, border_col, RoundedCornerShape::uniform(12.0))
                                                .rounded_corners(12.0)
                                                .padding(20.0),
                                            BoxSpec::new().content_alignment(Alignment::CENTER),
                                            move || {
                                                Text(
                                                    "No online CranDesk hosts found yet. Click Scan or enter an IP address above.",
                                                    Modifier::empty(),
                                                    text_style(13.0, muted, false),
                                                );
                                            },
                                        );
                                    } else {
                                        for peer in online_peers {
                                            PeerRowCard(host.clone(), peer);
                                        }
                                    }

                                    // 6. Desktop USB / ADB Android Devices (Variant 2 native 1-click control)
                                    if !state.usb_android_devices.is_empty() {
                                        SectionLabel(
                                            format!(
                                                "USB & ADB ANDROID ({})",
                                                state.usb_android_devices.len()
                                            ),
                                            Some("Native 120 Hz + full input, zero popups".into()),
                                        );
                                        for dev in state.usb_android_devices.iter().cloned() {
                                            let h = host.clone();
                                            let serial_click = dev.serial.clone();
                                            Row(
                                                Modifier::empty()
                                                    .fill_max_width()
                                                    .background(card_bg)
                                                    .border(1.0, border_col, RoundedCornerShape::uniform(12.0))
                                                    .rounded_corners(12.0)
                                                    .padding_symmetric(14.0, 12.0)
                                                    .clickable(move |_pt| {
                                                        h.0.on_connect_usb_android(serial_click.clone())
                                                    }),
                                                RowSpec::new()
                                                    .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
                                                    .vertical_alignment(VerticalAlignment::CenterVertically),
                                                move || {
                                                    Box(
                                                        Modifier::empty()
                                                            .size(Size::new(8.0, 8.0))
                                                            .background(cyan)
                                                            .rounded_corners(4.0),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {},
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
                                                                    text_style(14.0, text_primary, true),
                                                                );
                                                                Text(
                                                                    d.serial.clone(),
                                                                    Modifier::empty(),
                                                                    text_style(11.0, dim, false),
                                                                );
                                                            }
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(Color::rgba(0.11, 0.24, 0.34, 1.0))
                                                            .border(
                                                                1.0,
                                                                Color::rgba(0.24, 0.68, 0.88, 0.45),
                                                                RoundedCornerShape::uniform(6.0),
                                                            )
                                                            .rounded_corners(6.0)
                                                            .padding_symmetric(8.0, 4.0),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        {
                                                            let tr = dev.transport.clone();
                                                            move || {
                                                                Text(
                                                                    tr.clone(),
                                                                    Modifier::empty(),
                                                                    text_style(11.0, cyan, true),
                                                                );
                                                            }
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(accent)
                                                            .rounded_corners(8.0)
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
                                    }

                                    if !saved_peers.is_empty() {
                                        SectionLabel(
                                            format!("SAVED PEERS ({})", saved_peers.len()),
                                            Some("Offline or unreachable".into()),
                                        );
                                        for peer in saved_peers {
                                            PeerRowCard(host.clone(), peer);
                                        }
                                    }

                                    // 7. Trusted Peers — Permissions on This Device
                                    if !state.trusted_peers.is_empty() {
                                        SectionLabel(
                                            format!("TRUSTED PEERS ({})", state.trusted_peers.len()),
                                            Some("Permissions on this device".into()),
                                        );
                                        for tp in state.trusted_peers.iter().cloned() {
                                            let h = host.clone();
                                            Row(
                                                Modifier::empty()
                                                    .fill_max_width()
                                                    .background(card_bg)
                                                    .border(
                                                        1.0,
                                                        border_col,
                                                        RoundedCornerShape::uniform(12.0),
                                                    )
                                                    .rounded_corners(12.0)
                                                    .padding_symmetric(14.0, 12.0),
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
                                                                    text_style(14.0, text_primary, true),
                                                                );
                                                                let sub = if p.last_addr.is_empty() {
                                                                    "paired peer".to_owned()
                                                                } else {
                                                                    p.last_addr.clone()
                                                                };
                                                                Text(
                                                                    sub,
                                                                    Modifier::empty(),
                                                                    text_style(11.0, dim, false),
                                                                );
                                                            }
                                                        },
                                                    );
                                                    let h_tog = h.clone();
                                                    let pk_tog = tp.pubkey_hex.clone();
                                                    let allowed = tp.allow_control;
                                                    Box(
                                                        Modifier::empty()
                                                            .background(if allowed { green_soft } else { pill_bg })
                                                            .border(
                                                                1.0,
                                                                if allowed { green_border } else { border_col },
                                                                RoundedCornerShape::uniform(8.0),
                                                            )
                                                            .rounded_corners(8.0)
                                                            .padding_symmetric(11.0, 6.0)
                                                            .clickable(move |_pt| {
                                                                h_tog.0.on_set_peer_control(
                                                                    pk_tog.clone(),
                                                                    !allowed,
                                                                )
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        move || {
                                                            Text(
                                                                if allowed {
                                                                    "Control: Allowed"
                                                                } else {
                                                                    "View Only"
                                                                },
                                                                Modifier::empty(),
                                                                text_style(
                                                                    11.0,
                                                                    if allowed { green } else { muted },
                                                                    true,
                                                                ),
                                                            );
                                                        },
                                                    );
                                                    let h_rev = h.clone();
                                                    let pk_rev = tp.pubkey_hex.clone();
                                                    Box(
                                                        Modifier::empty()
                                                            .background(red_soft)
                                                            .border(
                                                                1.0,
                                                                red_border,
                                                                RoundedCornerShape::uniform(8.0),
                                                            )
                                                            .rounded_corners(8.0)
                                                            .padding_symmetric(10.0, 6.0)
                                                            .clickable(move |_pt| {
                                                                h_rev.0.on_revoke_peer(pk_rev.clone())
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {
                                                            Text(
                                                                "Forget",
                                                                Modifier::empty(),
                                                                text_style(
                                                                    11.0,
                                                                    Color::rgba(0.98, 0.62, 0.62, 1.0),
                                                                    false,
                                                                ),
                                                            );
                                                        },
                                                    );
                                                },
                                            );
                                        }
                                    }
                                }
                            },
                        );

                        // Right-edge draggable dark-theme scrollbar (auto-hides when content fits)
                        Box(
                            Modifier::empty()
                                .fill_max_size()
                                .padding_each(0.0, 6.0, 4.0, 6.0),
                            BoxSpec::new().content_alignment(Alignment::CENTER_END),
                            {
                                let scroll_bar_state = scroll_state.clone();
                                move || {
                                    Scrollbar(
                                        Modifier::empty().fill_max_height().width(8.0),
                                        scroll_bar_state.clone(),
                                        Axis::Vertical,
                                        ScrollbarSpec::default()
                                            .thickness(6.0)
                                            .colors(ScrollbarColors {
                                                track: Color::rgba(1.0, 1.0, 1.0, 0.04),
                                                thumb: Color::rgba(0.65, 0.72, 0.85, 0.34),
                                                dragged_thumb: Color::rgba(0.65, 0.78, 1.0, 0.68),
                                            }),
                                    );
                                }
                            },
                        );
                    }
                },
            );
        },
    );
}

#[composable]
fn PeerRowCard(host: DeskHostHandle, peer: PeerCard) {
    let card_bg = Color::rgba(0.088, 0.100, 0.132, 1.0);
    let offline_bg = Color::rgba(0.068, 0.078, 0.104, 1.0);
    let border_col = Color::rgba(0.18, 0.21, 0.28, 0.90);
    let green = Color::rgba(0.16, 0.78, 0.45, 1.0);
    let cyan = Color::rgba(0.26, 0.78, 0.96, 1.0);
    let amber = Color::rgba(0.95, 0.68, 0.18, 1.0);
    let text_primary = Color::rgba(0.96, 0.97, 1.0, 1.0);
    let muted = Color::rgba(0.58, 0.64, 0.74, 1.0);
    let dim = Color::rgba(0.42, 0.48, 0.58, 1.0);

    let ep_click = peer.endpoint.clone();
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(if peer.online { card_bg } else { offline_bg })
            .border(1.0, border_col, RoundedCornerShape::uniform(12.0))
            .rounded_corners(12.0)
            .padding_symmetric(14.0, 12.0)
            .clickable(move |_pt| host.0.on_connect(ep_click.clone())),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(10.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            Box(
                Modifier::empty()
                    .size(Size::new(8.0, 8.0))
                    .background(if peer.online { green } else { dim })
                    .rounded_corners(4.0),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {},
            );
            Column(
                Modifier::empty().weight(1.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(2.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                {
                    let p = peer.clone();
                    move || {
                        Text(
                            p.name.clone(),
                            Modifier::empty(),
                            text_style(14.5, if p.online { text_primary } else { muted }, true),
                        );
                        Text(
                            p.endpoint.clone(),
                            Modifier::empty(),
                            text_style(11.5, dim, false),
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
                                    Color::rgba(0.09, 0.23, 0.16, 1.0),
                                    green,
                                    Color::rgba(0.18, 0.65, 0.40, 0.45),
                                ),
                                PathKind::Wifi => (
                                    Color::rgba(0.10, 0.20, 0.34, 1.0),
                                    cyan,
                                    Color::rgba(0.24, 0.64, 0.90, 0.45),
                                ),
                                PathKind::Tailscale => (
                                    Color::rgba(0.20, 0.15, 0.34, 1.0),
                                    Color::rgba(0.76, 0.64, 1.0, 1.0),
                                    Color::rgba(0.58, 0.44, 0.90, 0.45),
                                ),
                                PathKind::Other => (
                                    Color::rgba(0.15, 0.17, 0.22, 1.0),
                                    muted,
                                    border_col,
                                ),
                            };
                            Box(
                                Modifier::empty()
                                    .background(badge_bg)
                                    .border(1.0, badge_bd, RoundedCornerShape::uniform(6.0))
                                    .rounded_corners(6.0)
                                    .padding_symmetric(8.0, 3.0),
                                BoxSpec::new().content_alignment(Alignment::CENTER),
                                move || {
                                    Text(
                                        kind.label(),
                                        Modifier::empty(),
                                        text_style(11.0, badge_fg, true),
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
                            Text("saved", Modifier::empty(), text_style(11.0, dim, false));
                        }
                    }
                },
            );
        },
    );
}

#[composable]
fn ApprovalBanner(host: DeskHostHandle, req: PendingApprovalUi) {
    let bg = Color::rgba(0.11, 0.16, 0.27, 0.98);
    let border = Color::rgba(0.26, 0.58, 0.98, 0.60);
    let green = Color::rgba(0.16, 0.72, 0.42, 1.0);
    let blue = Color::rgba(0.22, 0.54, 0.92, 1.0);
    let red = Color::rgba(0.68, 0.20, 0.22, 1.0);
    let muted = Color::rgba(0.76, 0.82, 0.90, 1.0);
    Row(
        Modifier::empty()
            .fill_max_width()
            .background(bg)
            .border(1.0, border, RoundedCornerShape::uniform(12.0))
            .rounded_corners(12.0)
            .padding(14.0),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(8.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            Column(
                Modifier::empty().weight(1.0),
                ColumnSpec::new()
                    .vertical_arrangement(LinearArrangement::spaced_by(3.0))
                    .horizontal_alignment(HorizontalAlignment::Start),
                {
                    let r = req.clone();
                    move || {
                        Text(
                            format!("Approve connection from {}?", r.name),
                            Modifier::empty(),
                            text_style(13.5, Color::WHITE, true),
                        );
                        Text(
                            format!("{}  •  Code: {}", r.peer_addr, r.code_display),
                            Modifier::empty(),
                            text_style(11.5, muted, false),
                        );
                    }
                },
            );
            let h1 = host.clone();
            let id1 = req.id.clone();
            Box(
                Modifier::empty()
                    .background(green)
                    .rounded_corners(8.0)
                    .padding_symmetric(11.0, 7.0)
                    .clickable(move |_pt| h1.0.on_approve_peer(id1.clone(), true)),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "Allow + Control",
                        Modifier::empty(),
                        text_style(11.5, Color::WHITE, true),
                    );
                },
            );
            let h2 = host.clone();
            let id2 = req.id.clone();
            Box(
                Modifier::empty()
                    .background(blue)
                    .rounded_corners(8.0)
                    .padding_symmetric(11.0, 7.0)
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
            let id3 = req.id.clone();
            Box(
                Modifier::empty()
                    .background(red)
                    .rounded_corners(8.0)
                    .padding_symmetric(11.0, 7.0)
                    .clickable(move |_pt| h3.0.on_deny_peer(id3.clone())),
                BoxSpec::new().content_alignment(Alignment::CENTER),
                || {
                    Text(
                        "Deny",
                        Modifier::empty(),
                        text_style(11.5, Color::WHITE, true),
                    );
                },
            );
        },
    );
}

/// `PartialEq`-compatible handle wrapping a video frame-presentation callback for `VideoSurfaceLayer`.
#[derive(Clone)]
struct FramePresentedCb(Rc<dyn Fn(u64, u32, u32)>);

impl PartialEq for FramePresentedCb {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[composable]
#[cfg(feature = "video")]
fn VideoSurfaceLayer(frames: cranpose::DecodedFrames, on_presented: FramePresentedCb) {
    cranpose::PlayerSurfaceIntake(
        frames,
        Modifier::empty().fill_max_size(),
        ContentScale::Fit,
        move |queue, presenter| {
            if let Some(frame) = queue.latest_frame() {
                let meta = frame.info().metadata;
                let (pw, ph) = frame.display_size();
                if presenter.present(frame, None).is_ok() {
                    (on_presented.0)(meta, pw, ph);
                }
            }
        },
    );
}

#[composable]
#[cfg(not(feature = "video"))]
fn VideoSurfaceLayer(_frames: cranpose::DecodedFrames, _on_presented: FramePresentedCb) {}

#[composable]
fn ViewerScreen(
    host: DeskHostHandle,
    state: DeskUiState,
    hud_visible: cranpose_core::MutableState<bool>,
) {
    let frame = if state.using_hw_video {
        None
    } else {
        host.0.current_frame()
    };
    let cursor = host.0.cursor_overlay();
    let hud_bg = Color::rgba(0.05, 0.06, 0.08, 0.82);
    let accent = Color::rgba(0.24, 0.62, 1.0, 1.0);
    let green = Color::rgba(0.20, 0.86, 0.48, 1.0);
    let cyan = Color::rgba(0.28, 0.78, 0.96, 1.0);
    let warn = Color::rgba(0.96, 0.70, 0.20, 1.0);
    let (fw, fh) = (state.frame_size.0.max(1) as f32, state.frame_size.1.max(1) as f32);
    let (dw, dh) = if state.display_size.0 > 1 && state.display_size.1 > 1 {
        (state.display_size.0 as f32, state.display_size.1 as f32)
    } else {
        (fw, fh)
    };
    let initial_reg = if state.region.2 > 0.01 && state.region.3 > 0.01 {
        state.region
    } else {
        (0.0, 0.0, 1.0, 1.0)
    };
    let initial_stream_reg = if state.stream_region.2 > 0.01 && state.stream_region.3 > 0.01 {
        state.stream_region
    } else {
        (0.0, 0.0, 1.0, 1.0)
    };
    // IMPORTANT: wrap Cells in Rc so recomposition, pointer_input(()), and HUD buttons
    // share the EXACT same live frame/display/region/cursor/modifier state (Cell::clone copies!).
    let view_size = remember(|| std::rc::Rc::new(std::cell::Cell::new((1280.0f32, 720.0f32))));
    let view_size_state = rememberMutableStateOf(|| (1280.0f32, 720.0f32));
    let frame_size_cell =
        remember(|| std::rc::Rc::new(std::cell::Cell::new((1920.0f32, 1080.0f32))));
    let disp_size_cell =
        remember(|| std::rc::Rc::new(std::cell::Cell::new((1920.0f32, 1080.0f32))));
    let region_cell =
        remember(|| std::rc::Rc::new(std::cell::Cell::new((0.0f32, 0.0f32, 1.0f32, 1.0f32))));
    let stream_region_state = rememberMutableStateOf(|| (0.0f32, 0.0f32, 1.0f32, 1.0f32));
    let stream_frame_size_state = rememberMutableStateOf(|| (0.0f32, 0.0f32));
    let cursor_cell = remember(|| std::rc::Rc::new(std::cell::Cell::new((0.5f32, 0.5f32))));
    let sent_mods = remember(|| std::rc::Rc::new(std::cell::Cell::new(0u8)));
    let preview_region = rememberMutableStateOf(|| None::<(f32, f32, f32, f32)>);
    let trackpad_zoom_gen = rememberMutableStateOf(|| 0u64);
    let preview_fallback_gen = rememberMutableStateOf(|| 0u64);
    let viewport_sync_gen = rememberMutableStateOf(|| 0u64);
    let last_canvas_size = remember(|| std::rc::Rc::new(std::cell::Cell::new((0.0f32, 0.0f32))));
    let top_clear_cell = remember(|| std::rc::Rc::new(std::cell::Cell::new(0.0f32)));
    let density_cell = remember(|| std::rc::Rc::new(std::cell::Cell::new(1.0f32)));
    let density = local_density().current().density().max(1.0);
    density_cell.with(|c| c.set(density));
    let ime_bottom = local_ime_insets().current().bottom.max(0.0);
    let safe_top = local_safe_area_insets().current().top.max(state.safe_top_dp);
    frame_size_cell.with(|c| c.set((fw, fh)));
    disp_size_cell.with(|c| c.set((dw, dh)));
    if stream_frame_size_state.get().0 <= 1.0 {
        stream_frame_size_state.set((fw, fh));
    }
    if !state.using_hw_video {
        stream_region_state.set(initial_stream_reg);
        stream_frame_size_state.set((fw, fh));
        if preview_region
            .get()
            .is_some_and(|pr| regions_approx_eq(pr, initial_stream_reg))
        {
            preview_region.set(None);
        }
    }
    // Keep `region_cell` synced with requested region unless a local pinch/zoom preview is live.
    if preview_region.get().is_none() {
        region_cell.with(|c| c.set(initial_reg));
    }
    let tool = rememberMutableStateOf(|| ViewerTool::Pointer);
    let drag_rect = rememberMutableStateOf(|| None::<(f32, f32, f32, f32)>);
    let gestures = remember(|| std::rc::Rc::new(std::cell::RefCell::new(GestureState::default())));
    if gestures.with(|g| g.borrow().touches.is_empty()) {
        cursor_cell.with(|c| c.set(state.cursor_disp));
    }
    let kbd_open = rememberMutableStateOf(|| false);
    let kbd_reseed = rememberMutableStateOf(|| 0u64);
    let kbd_is_open = kbd_open.get();
    let kbd_prev =
        remember(|| std::rc::Rc::new(std::cell::RefCell::new(soft_kbd_seed()))).with(Clone::clone);
    let kbd_suppress =
        remember(|| std::rc::Rc::new(std::cell::Cell::new(false))).with(Clone::clone);
    let kbd_open_flag =
        remember(|| std::rc::Rc::new(std::cell::Cell::new(false))).with(Clone::clone);
    let kbd_host_slot =
        remember(|| std::rc::Rc::new(std::cell::RefCell::new(host.clone()))).with(Clone::clone);
    kbd_open_flag.set(kbd_is_open);
    *kbd_host_slot.borrow_mut() = host.clone();

    // Stable remembered presentation callback so `VideoSurfaceLayer` never recomposes needlessly.
    let frame_presented_cb = remember({
        let host_slot = kbd_host_slot.clone();
        let srs = stream_region_state.clone();
        let sfss = stream_frame_size_state.clone();
        let pr = preview_region.clone();
        let rc = region_cell.with(Clone::clone);
        move || {
            FramePresentedCb(Rc::new(move |meta: u64, pw: u32, ph: u32| {
                let prev_sz = sfss.get();
                let next_sz = (pw.max(1) as f32, ph.max(1) as f32);
                sfss.set(next_sz);
                let h = host_slot.borrow().clone();
                if let Some(resolved_reg) = h.0.on_video_frame_presented(meta, pw, ph) {
                    srs.set(resolved_reg);
                    if pr.get().is_some_and(|p| regions_approx_eq(p, resolved_reg)) {
                        pr.set(None);
                    }
                } else if (prev_sz.0 - next_sz.0).abs() > 0.5
                    || (prev_sz.1 - next_sz.1).abs() > 0.5
                {
                    // Legacy host without region_tag: drop preview when presented frame
                    // dimensions change.
                    let cur_req = rc.get();
                    srs.set(cur_req);
                    if pr.get().is_some_and(|p| regions_approx_eq(p, cur_req)) {
                        pr.set(None);
                    }
                }
            }))
        }
    })
    .with(Clone::clone);

    // Synchronous TextFieldState listener forwards IME commits, Backspace, glide/swipe typing,
    // and voice dictation directly to the guest WITHOUT resetting the field on every keystroke
    // (zero Android imm.restartInput() storms and zero iOS delegate thrash).
    let kbd_state = remember({
        let prev = kbd_prev.clone();
        let suppress = kbd_suppress.clone();
        let open_flag = kbd_open_flag.clone();
        let host_slot = kbd_host_slot.clone();
        let reseed = kbd_reseed.clone();
        move || {
            let st = TextFieldState::new(soft_kbd_seed());
            let _ = st.add_listener(move |val| {
                if suppress.get() || !open_flag.get() {
                    *prev.borrow_mut() = val.text.clone();
                    return;
                }
                let (backspaces, inserted) = {
                    let mut p = prev.borrow_mut();
                    let delta = diff_soft_kbd(&p, &val.text);
                    *p = val.text.clone();
                    delta
                };
                if backspaces > 0 || !inserted.is_empty() {
                    let h = host_slot.borrow().clone();
                    emit_soft_kbd_delta(&h, backspaces, &inserted);
                }
                let char_len = val.text.chars().count();
                if char_len <= 2 || char_len >= 180 {
                    reseed.set(reseed.get().wrapping_add(1));
                }
            });
            st
        }
    })
    .with(Clone::clone);

    let kbd_action_handler = remember({
        let host_slot = kbd_host_slot.clone();
        move || {
            KeyboardActionHandler::new(move |_scope| {
                // Intentionally omit perform_default_action() so the software keyboard stays
                // open while pressing Return/Send continuously.
                let h = host_slot.borrow().clone();
                h.0.on_input(InputAction::Key {
                    key: DeskKey::Enter,
                    pressed: true,
                    modifiers: 0,
                });
                h.0.on_input(InputAction::Key {
                    key: DeskKey::Enter,
                    pressed: false,
                    modifiers: 0,
                });
            })
        }
    })
    .with(Clone::clone);

    let viewer_focus = remember(FocusRequester::new).with(Clone::clone);
    let kbd_focus = remember(FocusRequester::new).with(Clone::clone);

    // Gently re-seed the sentinel prefix only when the rolling buffer runs low (after 14+
    // consecutive Backspaces) or grows past 180 characters.
    let reseed_gen = kbd_reseed.get();
    LaunchedEffect(reseed_gen, {
        let st = kbd_state;
        let prev = kbd_prev.clone();
        let suppress = kbd_suppress.clone();
        move |_| async move {
            if reseed_gen == 0 {
                return;
            }
            let seed = soft_kbd_seed();
            suppress.set(true);
            *prev.borrow_mut() = seed.clone();
            let _ = st.set_text(seed);
            suppress.set(false);
        }
    });

    // Keep hardware keyboard focus on the viewer canvas (or shift focus to soft-keyboard field when opened).
    let vf_eff = viewer_focus.clone();
    let kf_eff = kbd_focus.clone();
    let st_eff = kbd_state;
    let prev_eff = kbd_prev.clone();
    let sup_eff = kbd_suppress.clone();
    LaunchedEffect(kbd_is_open, move |_| async move {
        if kbd_is_open {
            let seed = soft_kbd_seed();
            sup_eff.set(true);
            *prev_eff.borrow_mut() = seed.clone();
            let _ = st_eff.set_text(seed);
            sup_eff.set(false);
            delay(Duration::from_millis(25)).await;
            let _ = kf_eff.request_focus();
        } else {
            delay(Duration::from_millis(25)).await;
            let _ = vf_eff.request_focus();
        }
    });

    // Live settle commit for both 2-finger touch pinch, keyboard-resize reframing, and desktop
    // trackpad/wheel smooth zoom: sharpens to exact 1:1 native host resolution ~120 ms after
    // pausing fingers even BEFORE release, without duplicating any already-committed crop.
    let zoom_gen = trackpad_zoom_gen.get();
    LaunchedEffect(zoom_gen, {
        let h_zoom = host.clone();
        let pr_zoom = preview_region.clone();
        let rc_zoom = region_cell.with(Clone::clone);
        let vs_zoom = view_size.with(Clone::clone);
        let ds_zoom = disp_size_cell.with(Clone::clone);
        let dens_zoom = density_cell.with(Clone::clone);
        let pf_zoom = preview_fallback_gen.clone();
        let gs_zoom = gestures.with(Clone::clone);
        move |_| async move {
            if zoom_gen == 0 {
                return;
            }
            delay(Duration::from_millis(120)).await;
            if let Some(target) = pr_zoom.get() {
                rc_zoom.set(target);
                let (vw_z, vh_z) = vs_zoom.get();
                let (dw_z, dh_z) = ds_zoom.get();
                let host_crop = commit_visible_region_to_host(
                    &h_zoom,
                    vw_z,
                    vh_z,
                    dw_z,
                    dh_z,
                    target,
                    dens_zoom.get(),
                );
                {
                    let mut g = gs_zoom.borrow_mut();
                    g.live_zoom_sent_host = Some(host_crop);
                    g.live_zoom_sent_at = Some(std::time::Instant::now());
                }
                pf_zoom.set(pf_zoom.get().wrapping_add(1));
            }
        }
    });

    // Debounced viewport-resolution sync when canvas size changes (e.g. keyboard open/close,
    // orientation change, or desktop window resize) so host encodes exact 1:1 visible pixels
    // without spamming intermediate animation steps.
    let vp_gen = viewport_sync_gen.get();
    LaunchedEffect(vp_gen, {
        let h_vp = host.clone();
        let vs_vp = view_size.with(Clone::clone);
        let ds_vp = disp_size_cell.with(Clone::clone);
        let rc_vp = region_cell.with(Clone::clone);
        let dens_vp = density_cell.with(Clone::clone);
        move |_| async move {
            if vp_gen == 0 {
                return;
            }
            delay(Duration::from_millis(120)).await;
            let (vw_v, vh_v) = vs_vp.get();
            let (dw_v, dh_v) = ds_vp.get();
            let (vis_w, vis_h) = compute_visible_stream_viewport_px(
                vw_v,
                vh_v,
                dw_v,
                dh_v,
                rc_vp.get(),
                dens_vp.get(),
            );
            h_vp.0.on_viewport_size(vis_w, vis_h);
        }
    });

    // Safety fallback for legacy hosts (without region_tag) or extreme Wi-Fi stalls: compares
    // against `clamp_region_to_display(expected)` so overscrolled regions stay positioned cleanly
    // after the host's crisp cropped frame lands!
    let fb_gen = preview_fallback_gen.get();
    LaunchedEffect(fb_gen, {
        let h_fb = host.clone();
        let pr_fb = preview_region.clone();
        let sr_fb = stream_region_state.clone();
        let gs_fb = gestures.with(Clone::clone);
        move |_| async move {
            if fb_gen == 0 {
                return;
            }
            let Some(expected) = pr_fb.get() else {
                return;
            };
            let expected_host = clamp_region_to_display(expected);
            delay(Duration::from_millis(750)).await;
            if gs_fb.borrow().pinch_pending_region.is_some() {
                return;
            }
            if pr_fb.get() == Some(expected) && !regions_approx_eq(sr_fb.get(), expected_host) {
                // Ask host for a fresh IDR in case the SetRegion IDR was dropped over Wi-Fi.
                h_fb.0.on_request_keyframe();
                delay(Duration::from_millis(750)).await;
                if gs_fb.borrow().pinch_pending_region.is_none() && pr_fb.get() == Some(expected) {
                    sr_fb.set(expected_host);
                    if regions_approx_eq(expected, expected_host) {
                        pr_fb.set(None);
                    }
                }
            }
        }
    });

    let active_tool = tool.get();
    let display_reg = preview_region.get().unwrap_or(initial_reg);
    let zoom_factor = (1.0 / display_reg.2.max(0.08)).max(1.0 / display_reg.3.max(0.08));
    let is_overscrolled = !regions_approx_eq(display_reg, clamp_region_to_display(display_reg));
    let show_hud = hud_visible.get();
    let top_pad = 10.0 + safe_top;
    // Clearance height of iPhone status bar + HUD bar so edge auto-pan automatically pulls the
    // macOS top menu bar cleanly below system chrome and CranDesk buttons.
    let top_clear_dp = if show_hud {
        top_pad + if kbd_is_open { 120.0 } else { 88.0 }
    } else {
        top_pad + 26.0
    };
    top_clear_cell.with(|c| c.set(top_clear_dp));

    BoxWithConstraints(
        Modifier::empty().fill_max_size().background(Color::BLACK),
        move |bwc| {
            let cs = bwc.constraints();
            let finite_bounds = cs.max_width.is_finite()
                && cs.max_height.is_finite()
                && cs.max_width > 1.0
                && cs.max_height > 1.0;
            let effective_ime_bottom = if finite_bounds {
                ime_bottom.clamp(0.0, (cs.max_height - 140.0).max(0.0))
            } else {
                0.0
            };
            let (canvas_w, canvas_h) = if finite_bounds {
                let sz = compute_canvas_size_above_keyboard(cs.max_width, cs.max_height, ime_bottom);
                view_size.with(|c| c.set(sz));
                let cur_vs = view_size_state.get();
                if (cur_vs.0 - sz.0).abs() > 0.5 || (cur_vs.1 - sz.1).abs() > 0.5 {
                    view_size_state.set(sz);
                }
                let prev_sz = last_canvas_size.with(|c| c.get());
                if prev_sz.0 <= 1.0 {
                    last_canvas_size.with(|c| c.set(sz));
                    let (vis_w, vis_h) = compute_visible_stream_viewport_px(
                        sz.0,
                        sz.1,
                        dw,
                        dh,
                        region_cell.with(|c| c.get()),
                        density,
                    );
                    host.0.on_viewport_size(vis_w, vis_h);
                } else if (prev_sz.0 - sz.0).abs() > 1.0 || (prev_sz.1 - sz.1).abs() > 1.0 {
                    let width_changed = (prev_sz.0 - sz.0).abs() > 4.0;
                    let height_delta = (prev_sz.1 - sz.1).abs();
                    // Ignore minor QuickType/suggestion-bar height jitters (< 36 dp) while the
                    // keyboard is already open so typing never triggers spurious mid-sentence
                    // SetRegion encoder/decoder reopens; full keyboard open/close (~250-350 dp)
                    // and orientation changes still adapt immediately.
                    let significant_resize = width_changed || !kbd_is_open || height_delta >= 36.0;
                    if significant_resize {
                        last_canvas_size.with(|c| c.set(sz));
                        // When zoomed in and the keyboard opens/closes (or orientation changes),
                        // keep horizontal magnification constant so the canvas stays 100% full width
                        // and stream ONLY the visible above-keyboard region at exact 1:1 resolution!
                        let cur_reg = region_cell.with(|c| c.get());
                        let cur_y = cursor_cell.with(|c| c.get()).1;
                        if let Some(adapted) = adapt_region_for_viewport_resize(
                            cur_reg, prev_sz.0, prev_sz.1, sz.0, sz.1, dw, dh, cur_y,
                        ) {
                            region_cell.with(|c| c.set(adapted));
                            preview_region.set(Some(adapted));
                            trackpad_zoom_gen.set(trackpad_zoom_gen.get().wrapping_add(1));
                        } else {
                            viewport_sync_gen.set(viewport_sync_gen.get().wrapping_add(1));
                        }
                    }
                }
                sz
            } else {
                view_size.with(|c| c.get())
            };
            let _ = (canvas_w, canvas_h);
            let frame = frame.clone();
            let cursor = cursor.clone();
            let state = state.clone();
            let host = host.clone();
            let hud_visible = hud_visible.clone();
            let view_size = view_size.clone();
            let view_size_state = view_size_state.clone();
            let frame_size_cell = frame_size_cell.clone();
            let disp_size_cell = disp_size_cell.clone();
            let region_cell = region_cell.clone();
            let stream_region_state = stream_region_state.clone();
            let stream_frame_size_state = stream_frame_size_state.clone();
            let preview_region = preview_region.clone();
            let trackpad_zoom_gen = trackpad_zoom_gen.clone();
            let preview_fallback_gen = preview_fallback_gen.clone();
            let top_clear_cell = top_clear_cell.clone();
            let density_cell = density_cell.clone();
            let cursor_cell = cursor_cell.clone();
            let sent_mods_key = sent_mods.with(Clone::clone);
            let sent_mods_ptr = sent_mods.with(Clone::clone);
            let tool = tool.clone();
            let drag_rect = drag_rect.clone();
            let gestures = gestures.clone();
            let kbd_open = kbd_open.clone();
            let kbd_state = kbd_state;
            let kbd_focus = kbd_focus.clone();
            let kbd_open_key = kbd_open_flag.clone();
            let kbd_open_ptr = kbd_open_flag.clone();
            let kbd_action_outer = kbd_action_handler.clone();
            let frame_presented_outer = frame_presented_cb.clone();
            let viewer_focus = viewer_focus.clone();
            let vf_ptr = viewer_focus.clone();
            // Pad bottom by `effective_ime_bottom` so the inner canvas Box is guaranteed by layout
            // to span 100% of full screen width and sit directly on top of the software keyboard.
            Box(
                Modifier::empty()
                    .fill_max_size()
                    .background(Color::BLACK)
                    .padding_each(0.0, 0.0, 0.0, effective_ime_bottom),
                BoxSpec::new().content_alignment(Alignment::TOP_START),
                move || {
                    let frame = frame.clone();
                    let cursor = cursor.clone();
                    let state = state.clone();
                    let host = host.clone();
                    let hud_visible = hud_visible.clone();
                    let view_size = view_size.clone();
                    let view_size_state = view_size_state.clone();
                    let frame_size_cell = frame_size_cell.clone();
                    let disp_size_cell = disp_size_cell.clone();
                    let region_cell = region_cell.clone();
                    let stream_region_state = stream_region_state.clone();
                    let stream_frame_size_state = stream_frame_size_state.clone();
                    let preview_region = preview_region.clone();
                    let trackpad_zoom_gen = trackpad_zoom_gen.clone();
                    let preview_fallback_gen = preview_fallback_gen.clone();
                    let top_clear_cell = top_clear_cell.clone();
                    let density_cell = density_cell.clone();
                    let cursor_cell = cursor_cell.clone();
                    let sent_mods_key = sent_mods_key.clone();
                    let sent_mods_ptr = sent_mods_ptr.clone();
                    let tool = tool.clone();
                    let drag_rect = drag_rect.clone();
                    let gestures = gestures.clone();
                    let kbd_open = kbd_open.clone();
                    let kbd_focus = kbd_focus.clone();
                    let kbd_open_key = kbd_open_key.clone();
                    let kbd_open_ptr = kbd_open_ptr.clone();
                    let kbd_action_outer = kbd_action_outer.clone();
                    let frame_presented_inner = frame_presented_outer.clone();
                    let viewer_focus = viewer_focus.clone();
                    let vf_ptr = vf_ptr.clone();
                    Box(
                        Modifier::empty()
                            .fill_max_size()
                            .clip_to_bounds()
                            .focus_requester(&viewer_focus)
                    .focusable()
                    .on_preview_key_event({
                        let h = host.clone();
                        let sm = sent_mods_key.clone();
                        move |event| {
                            let pressed = matches!(event.type_(), KeyEventType::KeyDown);
                            // While the mobile soft-keyboard bridge is open, let unmodified
                            // printable characters flow into BasicTextField so its synchronous
                            // TextFieldState listener emits Unicode InputAction::Text once.
                            if kbd_open_key.get()
                                && event.has_text()
                                && !event.is_ctrl_pressed()
                                && !event.is_alt_pressed()
                                && !event.is_meta_pressed()
                                && !matches!(
                                    event.key(),
                                    UiKey::Enter
                                        | UiKey::NumPadEnter
                                        | UiKey::Backspace
                                        | UiKey::Tab
                                        | UiKey::Escape
                                        | UiKey::Delete
                                        | UiKey::DirectionLeft
                                        | UiKey::DirectionRight
                                        | UiKey::DirectionUp
                                        | UiKey::DirectionDown
                                )
                            {
                                return false;
                            }
                            if let Some((key, modifiers)) = map_key(event) {
                                if let Some(bit) = desk_mod_bit(key) {
                                    let next = if pressed {
                                        sm.get() | bit
                                    } else {
                                        sm.get() & !bit
                                    };
                                    sm.set(next);
                                    h.0.on_input(InputAction::Key {
                                        key,
                                        pressed,
                                        modifiers: next,
                                    });
                                } else {
                                    release_stale_mods(&h, &sm, modifiers);
                                    h.0.on_input(InputAction::Key {
                                        key,
                                        pressed,
                                        modifiers,
                                    });
                                }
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
                    }),
                BoxSpec::new().content_alignment(Alignment::TOP_START),
                move || {
                    let frame = frame.clone();
                    let cursor = cursor.clone();
                    let state_canvas = state.clone();
                    let host_canvas = host.clone();
                    let view_size_canvas = view_size.clone();
                    let view_size_state = view_size_state.clone();
                    let frame_size_cell = frame_size_cell.clone();
                    let disp_size_cell_canvas = disp_size_cell.clone();
                    let region_cell_canvas = region_cell.clone();
                    let stream_region_state = stream_region_state.clone();
                    let stream_frame_size_state = stream_frame_size_state.clone();
                    let preview_region_canvas = preview_region.clone();
                    let trackpad_zoom_gen = trackpad_zoom_gen.clone();
                    let preview_fallback_gen_canvas = preview_fallback_gen.clone();
                    let top_clear_cell = top_clear_cell.clone();
                    let density_cell_canvas = density_cell.clone();
                    let cursor_cell_canvas = cursor_cell.clone();
                    let sent_mods_ptr = sent_mods_ptr.clone();
                    let tool_canvas = tool.clone();
                    let drag_rect = drag_rect.clone();
                    let gestures = gestures.clone();
                    let kbd_open_ptr = kbd_open_ptr.clone();
                    let frame_presented_inner = frame_presented_inner.clone();
                    let vf_ptr = vf_ptr.clone();
                    // Dedicated interactive remote canvas sibling underneath HUD/approval overlays
                    // so clicking or hovering HUD buttons never leaks pointer events to the host.
                    Box(
                        Modifier::empty()
                            .fill_max_size()
                            .pointer_input((), {
                        let h = host_canvas.clone();
                        let vs = view_size_canvas.with(Clone::clone);
                        let fsc = frame_size_cell.with(Clone::clone);
                        let dsc = disp_size_cell_canvas.with(Clone::clone);
                        let rc = region_cell_canvas.with(Clone::clone);
                        let cc = cursor_cell_canvas.with(Clone::clone);
                        let tool_st = tool_canvas.clone();
                        let drag_st = drag_rect.clone();
                        let gs = gestures.with(Clone::clone);
                        let vf_ptr = vf_ptr.clone();
                        let sm_ptr = sent_mods_ptr.clone();
                        let kbd_open_ptr = kbd_open_ptr.clone();
                        let pr_ptr = preview_region_canvas.clone();
                        let zg_ptr = trackpad_zoom_gen.clone();
                        let pf_ptr = preview_fallback_gen_canvas.clone();
                        let tcc_ptr = top_clear_cell.with(Clone::clone);
                        let dens_ptr = density_cell_canvas.with(Clone::clone);
                        move |scope| {
                            let h = h.clone();
                            let vs = vs.clone();
                            let fsc = fsc.clone();
                            let dsc = dsc.clone();
                            let rc = rc.clone();
                            let cc = cc.clone();
                            let tool_st = tool_st.clone();
                            let drag_st = drag_st.clone();
                            let gs = gs.clone();
                            let vf_ptr = vf_ptr.clone();
                            let sm_ptr = sm_ptr.clone();
                            let kbd_open_ptr = kbd_open_ptr.clone();
                            let pr_ptr = pr_ptr.clone();
                            let zg_ptr = zg_ptr.clone();
                            let pf_ptr = pf_ptr.clone();
                            let tcc_ptr = tcc_ptr.clone();
                            let dens_ptr = dens_ptr.clone();
                            async move {
                                scope
                                    .await_pointer_event_scope(|ev_scope| async move {
                                        loop {
                                            let event = ev_scope.await_pointer_event().await;
                                            if let Some(actual) = event.modifiers {
                                                release_stale_mods(
                                                    &h,
                                                    &sm_ptr,
                                                    ui_mods_to_desk(actual),
                                                );
                                            }
                                            let sz = ev_scope.size();
                                            let (vw, vh) = if sz.width > 1.0 && sz.height > 1.0 {
                                                vs.set((sz.width, sz.height));
                                                (sz.width, sz.height)
                                            } else {
                                                vs.get()
                                            };
                                            let _ = fsc.get();
                                            let (dw, dh) = dsc.get();
                                            let disp_aspect = dw / dh.max(1.0);
                                            let view_aspect = vw / vh.max(1.0);
                                            let reg = rc.get();
                                            let (_, oy_px, rw_px, rh_px) =
                                                view_fit_rect(vw, vh, dw, dh, reg);
                                            let ((vx, vy), (dx, dy)) = map_pointer_in_view(
                                                event.position.x,
                                                event.position.y,
                                                vw,
                                                vh,
                                                dw,
                                                dh,
                                                reg,
                                            );
                                            let cur_tool = tool_st.get();

                                            // Trackpad pinch / Ctrl+wheel smooth zoom anchored under cursor:
                                            // instant local GPU preview + live 150ms native host sharpening
                                            // + 120ms final settle commit!
                                            if event.kind == PointerEventKind::Zoom {
                                                let next = zoom_region_fill(
                                                    reg,
                                                    vx,
                                                    vy,
                                                    event.zoom_delta,
                                                    disp_aspect,
                                                    view_aspect,
                                                );
                                                rc.set(next);
                                                pr_ptr.set(Some(next));
                                                let host_crop = clamp_region_to_display(next);
                                                {
                                                    let mut g = gs.borrow_mut();
                                                    if g.live_zoom_sent_at.is_none() {
                                                        g.live_zoom_sent_at =
                                                            Some(std::time::Instant::now());
                                                        g.live_zoom_sent_host =
                                                            Some(clamp_region_to_display(reg));
                                                    }
                                                    if should_commit_live_zoom(
                                                        g.live_zoom_sent_host,
                                                        g.live_zoom_sent_at.map(|t| t.elapsed()),
                                                        host_crop,
                                                        Duration::from_millis(150),
                                                    ) {
                                                        g.live_zoom_sent_host = Some(host_crop);
                                                        g.live_zoom_sent_at =
                                                            Some(std::time::Instant::now());
                                                        let _ = commit_visible_region_to_host(
                                                            &h,
                                                            vw,
                                                            vh,
                                                            dw,
                                                            dh,
                                                            next,
                                                            dens_ptr.get(),
                                                        );
                                                        pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                    }
                                                }
                                                zg_ptr.set(zg_ptr.get().wrapping_add(1));
                                                continue;
                                            }

                                            // Mobile MacBook-trackpad mode: cursor follows finger relatively
                                            // (never teleports under finger), with full 1/2/3-finger macOS gestures:
                                            //  - 1-finger slide: relative cursor (auto-pans edges when zoomed)
                                            //  - 1-finger tap / double-tap: left click / double click at cursor
                                            //  - 1-finger tap + tap-hold + slide: left-button drag (text selection/window move)
                                            //  - 1-finger long-press (450ms) or 2-finger tap: right click at cursor
                                            //  - 2-finger parallel swipe: smooth 2-axis scroll
                                            //  - 2-finger pinch (+ midpoint pan): full-screen host-side ROI zoom
                                            //  - 3-finger swipe: pan zoomed screen, or Mission Control/Spaces at 1.0x
                                            //  - 3-finger tap: middle click at cursor
                                            if event.source == PointerSource::Touch {
                                                let mut g = gs.borrow_mut();
                                                match event.kind {
                                                    PointerEventKind::Down => {
                                                        let now = std::time::Instant::now();
                                                        let was_empty = g.touches.is_empty();
                                                        g.touches.insert(
                                                            event.id,
                                                            (event.position, event.position, now, false),
                                                        );
                                                        let n = g.touches.len();
                                                        if was_empty {
                                                            g.max_touches = 1;
                                                            g.gesture_start = Some(now);
                                                            g.gesture_moved = false;
                                                            g.two_mode = TwoFingerMode::Undecided;
                                                            g.scroll_accum = (0.0, 0.0);
                                                            g.three_start_mid = None;
                                                            g.three_fired_shortcut = false;
                                                        } else if n > g.max_touches {
                                                            g.max_touches = n;
                                                        }

                                                        if n == 2 {
                                                            g.pending_drag = false;
                                                            if g.dragging_left {
                                                                let (cx, cy) = cc.get();
                                                                g.dragging_left = false;
                                                                h.0.on_input(InputAction::PointerButton {
                                                                    button: MouseButton::Left,
                                                                    pressed: false,
                                                                    x: cx,
                                                                    y: cy,
                                                                });
                                                            }
                                                            let pts: Vec<Point> =
                                                                g.touches.values().map(|v| v.1).collect();
                                                            let ddx = pts[0].x - pts[1].x;
                                                            let ddy = pts[0].y - pts[1].y;
                                                            let dist = (ddx * ddx + ddy * ddy).sqrt().max(1.0);
                                                            let mid = Point {
                                                                x: (pts[0].x + pts[1].x) * 0.5,
                                                                y: (pts[0].y + pts[1].y) * 0.5,
                                                            };
                                                            g.pinch_init_dist = Some(dist);
                                                            g.pinch_prev_dist = Some(dist);
                                                            g.two_init_mid = Some(mid);
                                                            g.multi_prev_mid = Some(mid);
                                                            g.two_mode = TwoFingerMode::Undecided;
                                                            g.live_zoom_sent_host =
                                                                Some(clamp_region_to_display(reg));
                                                            g.live_zoom_sent_at = Some(now);
                                                            drag_st.set(None);
                                                        } else if n >= 3 {
                                                            let pts: Vec<Point> =
                                                                g.touches.values().map(|v| v.1).collect();
                                                            let inv = 1.0 / pts.len() as f32;
                                                            let mid = Point {
                                                                x: pts.iter().map(|p| p.x).sum::<f32>() * inv,
                                                                y: pts.iter().map(|p| p.y).sum::<f32>() * inv,
                                                            };
                                                            g.multi_prev_mid = Some(mid);
                                                            g.three_start_mid = Some(mid);
                                                            g.three_fired_shortcut = false;
                                                            g.two_mode = TwoFingerMode::Undecided;
                                                            drag_st.set(None);
                                                        } else if n == 1 && cur_tool == ViewerTool::ZoomArea {
                                                            g.drag_start = Some(event.position);
                                                            drag_st.set(Some((vx, vy, vx, vy)));
                                                        } else if n == 1
                                                            && cur_tool == ViewerTool::Pointer
                                                            && let Some(prev_at) = g.last_tap_up.take()
                                                            && prev_at.elapsed() <= std::time::Duration::from_millis(380)
                                                        {
                                                            // Second tap down soon after first tap: wait to see whether
                                                            // the user slides (fresh clickState=1 drag for windows/text)
                                                            // or lifts without moving (real clickState=2 double-click).
                                                            g.pending_drag = true;
                                                        }
                                                    }
                                                    PointerEventKind::Move => {
                                                        let n_active = g.touches.len();
                                                        let move_thresh_sq = if n_active >= 2 { 144.0 } else { 16.0 };
                                                        let update = g.touches.get_mut(&event.id).map(|entry| {
                                                            let prev_pos = entry.1;
                                                            entry.1 = event.position;
                                                            let mdx = event.position.x - entry.0.x;
                                                            let mdy = event.position.y - entry.0.y;
                                                            if mdx * mdx + mdy * mdy > move_thresh_sq {
                                                                entry.3 = true;
                                                            }
                                                            (prev_pos, entry.3)
                                                        });
                                                        if let Some((prev_pos, moved)) = update {
                                                            if moved {
                                                                g.gesture_moved = true;
                                                            }
                                                            if n_active >= 3 {
                                                                let pts: Vec<Point> =
                                                                    g.touches.values().map(|v| v.1).collect();
                                                                let inv = 1.0 / pts.len() as f32;
                                                                let mid = Point {
                                                                    x: pts.iter().map(|p| p.x).sum::<f32>() * inv,
                                                                    y: pts.iter().map(|p| p.y).sum::<f32>() * inv,
                                                                };
                                                                let can_pan = reg.2 < 0.99
                                                                    || reg.3 < 0.99
                                                                    || reg.0.abs() > 0.002
                                                                    || reg.1.abs() > 0.002;
                                                                if can_pan {
                                                                    if let Some(pm) = g.multi_prev_mid {
                                                                        let dvx = (mid.x - pm.x) / rw_px.max(1.0);
                                                                        let dvy = (mid.y - pm.y) / rh_px.max(1.0);
                                                                        let next = pan_region(reg, dvx, dvy);
                                                                        rc.set(next);
                                                                        pr_ptr.set(Some(next));
                                                                        sync_cursor_to_zoom_center(&h, &cc, next);
                                                                        let _ = commit_visible_region_to_host(
                                                                            &h,
                                                                            vw,
                                                                            vh,
                                                                            dw,
                                                                            dh,
                                                                            next,
                                                                            dens_ptr.get(),
                                                                        );
                                                                        pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                                    }
                                                                } else if !g.three_fired_shortcut
                                                                    && let Some(start) = g.three_start_mid
                                                                {
                                                                    let ddx = mid.x - start.x;
                                                                    let ddy = mid.y - start.y;
                                                                    if ddx.hypot(ddy) >= 42.0 {
                                                                        g.three_fired_shortcut = true;
                                                                        g.gesture_moved = true;
                                                                        let arrow = if ddx.abs() > ddy.abs() {
                                                                            if ddx < 0.0 {
                                                                                DeskKey::Right
                                                                            } else {
                                                                                DeskKey::Left
                                                                            }
                                                                        } else if ddy < 0.0 {
                                                                            DeskKey::Up
                                                                        } else {
                                                                            DeskKey::Down
                                                                        };
                                                                        h.0.on_input(InputAction::Key {
                                                                            key: arrow,
                                                                            pressed: true,
                                                                            modifiers: mods::CTRL,
                                                                        });
                                                                        h.0.on_input(InputAction::Key {
                                                                            key: arrow,
                                                                            pressed: false,
                                                                            modifiers: 0,
                                                                        });
                                                                    }
                                                                }
                                                                g.multi_prev_mid = Some(mid);
                                                            } else if n_active == 2 && g.max_touches == 2 {
                                                                let pts: Vec<Point> =
                                                                    g.touches.values().map(|v| v.1).collect();
                                                                let ddx = pts[0].x - pts[1].x;
                                                                let ddy = pts[0].y - pts[1].y;
                                                                let dist = (ddx * ddx + ddy * ddy).sqrt().max(1.0);
                                                                let mid = Point {
                                                                    x: (pts[0].x + pts[1].x) * 0.5,
                                                                    y: (pts[0].y + pts[1].y) * 0.5,
                                                                };
                                                                let prev_mode = g.two_mode;
                                                                if let (Some(d0), Some(m0)) =
                                                                    (g.pinch_init_dist, g.two_init_mid)
                                                                {
                                                                    g.two_mode = classify_two_finger(
                                                                        prev_mode, d0, dist, m0, mid,
                                                                    );
                                                                }
                                                                if g.two_mode != TwoFingerMode::Undecided {
                                                                    g.gesture_moved = true;
                                                                }
                                                                if prev_mode == TwoFingerMode::Scroll
                                                                    && g.two_mode == TwoFingerMode::Pinch
                                                                {
                                                                    // Seamless promotion from scroll to pinch without jump.
                                                                    g.pinch_prev_dist = Some(dist);
                                                                    g.multi_prev_mid = Some(mid);
                                                                }
                                                                match g.two_mode {
                                                                    TwoFingerMode::Pinch => {
                                                                        let mut next = reg;
                                                                        if let Some(pm) = g.multi_prev_mid {
                                                                            let dvx = (mid.x - pm.x) / rw_px.max(1.0);
                                                                            let dvy = (mid.y - pm.y) / rh_px.max(1.0);
                                                                            next = pan_region(next, dvx, dvy);
                                                                        }
                                                                        if let Some(pd) = g.pinch_prev_dist {
                                                                            let factor = dist / pd.max(1.0);
                                                                            let ((amx, amy), _) = map_pointer_in_view(
                                                                                mid.x, mid.y, vw, vh, dw, dh, next,
                                                                            );
                                                                            if (factor - 1.0).abs() > 0.002 {
                                                                                next = zoom_region_fill(
                                                                                    next,
                                                                                    amx.clamp(-0.25, 1.25),
                                                                                    amy.clamp(-0.25, 1.25),
                                                                                    factor,
                                                                                    disp_aspect,
                                                                                    view_aspect,
                                                                                );
                                                                                g.pinch_prev_dist = Some(dist);
                                                                            }
                                                                        }
                                                                        g.multi_prev_mid = Some(mid);
                                                                        rc.set(next);
                                                                        // Keep cursor tracking the center of the zoomed area!
                                                                        sync_cursor_to_zoom_center(&h, &cc, next);
                                                                        // 120fps local GPU preview + live native host
                                                                        // sharpening every ~150 ms (and 120 ms on pause)
                                                                        // WITHOUT waiting for fingers to lift!
                                                                        g.pinch_pending_region = Some(next);
                                                                        pr_ptr.set(Some(next));
                                                                        let host_crop = clamp_region_to_display(next);
                                                                        if should_commit_live_zoom(
                                                                            g.live_zoom_sent_host,
                                                                            g.live_zoom_sent_at.map(|t| t.elapsed()),
                                                                            host_crop,
                                                                            Duration::from_millis(150),
                                                                        ) {
                                                                            g.live_zoom_sent_host = Some(host_crop);
                                                                            g.live_zoom_sent_at =
                                                                                Some(std::time::Instant::now());
                                                                            let _ = commit_visible_region_to_host(
                                                                                &h,
                                                                                vw,
                                                                                vh,
                                                                                dw,
                                                                                dh,
                                                                                next,
                                                                                dens_ptr.get(),
                                                                            );
                                                                            pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                                        }
                                                                        zg_ptr.set(zg_ptr.get().wrapping_add(1));
                                                                    }
                                                                    TwoFingerMode::Scroll => {
                                                                        if let Some(pm) = g.multi_prev_mid {
                                                                            g.scroll_accum.0 += (mid.x - pm.x) * 2.2;
                                                                            g.scroll_accum.1 += (mid.y - pm.y) * 2.2;
                                                                            let sx = g.scroll_accum.0.trunc();
                                                                            let sy = g.scroll_accum.1.trunc();
                                                                            if sx.abs() >= 1.0 || sy.abs() >= 1.0 {
                                                                                g.scroll_accum.0 -= sx;
                                                                                g.scroll_accum.1 -= sy;
                                                                                h.0.on_input(InputAction::Scroll {
                                                                                    dx: sx,
                                                                                    dy: sy,
                                                                                });
                                                                            }
                                                                        }
                                                                        g.multi_prev_mid = Some(mid);
                                                                    }
                                                                    TwoFingerMode::Undecided => {}
                                                                }
                                                            } else if n_active == 1 && g.max_touches == 1 {
                                                                if cur_tool == ViewerTool::ZoomArea {
                                                                    if let Some(start) = g.drag_start {
                                                                        let ((sx, sy), _) = map_pointer_in_view(
                                                                            start.x, start.y, vw, vh, dw, dh, reg,
                                                                        );
                                                                        drag_st.set(Some((
                                                                            sx.clamp(0.0, 1.0).min(vx.clamp(0.0, 1.0)),
                                                                            sy.clamp(0.0, 1.0).min(vy.clamp(0.0, 1.0)),
                                                                            sx.clamp(0.0, 1.0).max(vx.clamp(0.0, 1.0)),
                                                                            sy.clamp(0.0, 1.0).max(vy.clamp(0.0, 1.0)),
                                                                        )));
                                                                    }
                                                                } else if cur_tool == ViewerTool::Pan {
                                                                    let dvx = (event.position.x - prev_pos.x)
                                                                        / rw_px.max(1.0);
                                                                    let dvy = (event.position.y - prev_pos.y)
                                                                        / rh_px.max(1.0);
                                                                    let next = pan_region(reg, dvx, dvy);
                                                                    rc.set(next);
                                                                    pr_ptr.set(Some(next));
                                                                    sync_cursor_to_zoom_center(&h, &cc, next);
                                                                    let _ = commit_visible_region_to_host(
                                                                        &h,
                                                                        vw,
                                                                        vh,
                                                                        dw,
                                                                        dh,
                                                                        next,
                                                                        dens_ptr.get(),
                                                                    );
                                                                    pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                                } else if g.dragging_left || moved {
                                                                    if g.pending_drag {
                                                                        g.pending_drag = false;
                                                                        g.dragging_left = true;
                                                                        let (cur_x, cur_y) = cc.get();
                                                                        h.0.on_input(InputAction::PointerDragStart {
                                                                            button: MouseButton::Left,
                                                                            x: cur_x,
                                                                            y: cur_y,
                                                                        });
                                                                    }
                                                                    // Relative MacBook trackpad cursor: 0.75x..1.0x precision matching
                                                                    // finger travel on screen, gently boosting only on fast flicks.
                                                                    let step_x = event.position.x - prev_pos.x;
                                                                    let step_y = event.position.y - prev_pos.y;
                                                                    let gain = trackpad_gain(step_x.hypot(step_y));
                                                                    let ddx = (step_x * gain / rw_px.max(1.0)) * reg.2;
                                                                    let ddy = (step_y * gain / rh_px.max(1.0)) * reg.3;
                                                                    let (cur_x, cur_y) = cc.get();
                                                                    let nx = (cur_x + ddx).clamp(0.0, 1.0);
                                                                    let ny = (cur_y + ddy).clamp(0.0, 1.0);
                                                                    cc.set((nx, ny));
                                                                    // Auto-pan zoomed viewport when cursor pushes past visible edges,
                                                                    // automatically pulling the macOS menu bar below iPhone system bar & HUD!
                                                                    if reg.2 < 0.99
                                                                        || reg.3 < 0.99
                                                                        || reg.0.abs() > 0.002
                                                                        || reg.1.abs() > 0.002
                                                                    {
                                                                        let next = auto_pan_region_for_cursor(
                                                                            reg,
                                                                            nx,
                                                                            ny,
                                                                            oy_px,
                                                                            rh_px,
                                                                            tcc_ptr.get(),
                                                                        );
                                                                        if (next.0 - reg.0).abs() > 0.001
                                                                            || (next.1 - reg.1).abs() > 0.001
                                                                        {
                                                                            rc.set(next);
                                                                            pr_ptr.set(Some(next));
                                                                            let _ = commit_visible_region_to_host(
                                                                                &h,
                                                                                vw,
                                                                                vh,
                                                                                dw,
                                                                                dh,
                                                                                next,
                                                                                dens_ptr.get(),
                                                                            );
                                                                            pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                                        }
                                                                    }
                                                                    h.0.on_input(InputAction::PointerMoveAbs {
                                                                        x: nx,
                                                                        y: ny,
                                                                    });
                                                                }
                                                            }
                                                        }
                                                    }
                                                    PointerEventKind::Up | PointerEventKind::Cancel => {
                                                        let _ = g.touches.remove(&event.id);
                                                        if g.touches.len() < 2 {
                                                            g.pinch_init_dist = None;
                                                            g.pinch_prev_dist = None;
                                                            g.two_init_mid = None;
                                                            g.multi_prev_mid = None;
                                                            g.live_zoom_sent_host = None;
                                                            g.live_zoom_sent_at = None;
                                                            if let Some(final_reg) = g.pinch_pending_region.take() {
                                                                rc.set(final_reg);
                                                                pr_ptr.set(Some(final_reg));
                                                                sync_cursor_to_zoom_center(&h, &cc, final_reg);
                                                                let _ = commit_visible_region_to_host(
                                                                    &h,
                                                                    vw,
                                                                    vh,
                                                                    dw,
                                                                    dh,
                                                                    final_reg,
                                                                    dens_ptr.get(),
                                                                );
                                                                pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                            }
                                                        }
                                                        if g.touches.is_empty() {
                                                            let (cx, cy) = cc.get();
                                                            if g.pending_drag {
                                                                g.pending_drag = false;
                                                                g.last_tap_up = None;
                                                                if event.kind == PointerEventKind::Up {
                                                                    // Second tap lifted without sliding: real double-click (clickState=2).
                                                                    h.0.on_input(InputAction::PointerButton {
                                                                        button: MouseButton::Left,
                                                                        pressed: true,
                                                                        x: cx,
                                                                        y: cy,
                                                                    });
                                                                    h.0.on_input(InputAction::PointerButton {
                                                                        button: MouseButton::Left,
                                                                        pressed: false,
                                                                        x: cx,
                                                                        y: cy,
                                                                    });
                                                                }
                                                            } else if g.dragging_left {
                                                                g.dragging_left = false;
                                                                g.last_tap_up = None;
                                                                h.0.on_input(InputAction::PointerButton {
                                                                    button: MouseButton::Left,
                                                                    pressed: false,
                                                                    x: cx,
                                                                    y: cy,
                                                                });
                                                            } else if event.kind == PointerEventKind::Up
                                                                && cur_tool == ViewerTool::ZoomArea
                                                            {
                                                                if let Some(start) = g.drag_start.take() {
                                                                    let ((sx, sy), _) = map_pointer_in_view(
                                                                        start.x, start.y, vw, vh, dw, dh, reg,
                                                                    );
                                                                    let (x0, y0, x1, y1) = (
                                                                        sx.clamp(0.0, 1.0).min(vx.clamp(0.0, 1.0)),
                                                                        sy.clamp(0.0, 1.0).min(vy.clamp(0.0, 1.0)),
                                                                        sx.clamp(0.0, 1.0).max(vx.clamp(0.0, 1.0)),
                                                                        sy.clamp(0.0, 1.0).max(vy.clamp(0.0, 1.0)),
                                                                    );
                                                                    drag_st.set(None);
                                                                    if x1 - x0 >= 0.04 && y1 - y0 >= 0.04 {
                                                                        let next = expand_box_to_viewport(
                                                                            reg.0 + x0 * reg.2,
                                                                            reg.1 + y0 * reg.3,
                                                                            (x1 - x0) * reg.2,
                                                                            (y1 - y0) * reg.3,
                                                                            disp_aspect,
                                                                            view_aspect,
                                                                        );
                                                                        rc.set(next);
                                                                        pr_ptr.set(Some(next));
                                                                        sync_cursor_to_zoom_center(&h, &cc, next);
                                                                        let _ = commit_visible_region_to_host(
                                                                            &h,
                                                                            vw,
                                                                            vh,
                                                                            dw,
                                                                            dh,
                                                                            next,
                                                                            dens_ptr.get(),
                                                                        );
                                                                        pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                                        tool_st.set(ViewerTool::Pointer);
                                                                    }
                                                                }
                                                            } else if event.kind == PointerEventKind::Up
                                                                && !g.gesture_moved
                                                            {
                                                                let held = g
                                                                    .gesture_start
                                                                    .map_or(Duration::ZERO, |t| t.elapsed());
                                                                let button = match g.max_touches {
                                                                    3 if held < Duration::from_millis(380) => {
                                                                        g.last_tap_up = None;
                                                                        Some(MouseButton::Middle)
                                                                    }
                                                                    2 if held < Duration::from_millis(380) => {
                                                                        g.last_tap_up = None;
                                                                        Some(MouseButton::Right)
                                                                    }
                                                                    1 => {
                                                                        if held >= Duration::from_millis(450) {
                                                                            g.last_tap_up = None;
                                                                            Some(MouseButton::Right)
                                                                        } else {
                                                                            g.last_tap_up = Some(std::time::Instant::now());
                                                                            Some(MouseButton::Left)
                                                                        }
                                                                    }
                                                                    _ => None,
                                                                };
                                                                if let Some(button) = button {
                                                                    h.0.on_input(InputAction::PointerButton {
                                                                        button,
                                                                        pressed: true,
                                                                        x: cx,
                                                                        y: cy,
                                                                    });
                                                                    h.0.on_input(InputAction::PointerButton {
                                                                        button,
                                                                        pressed: false,
                                                                        x: cx,
                                                                        y: cy,
                                                                    });
                                                                }
                                                            }
                                                            g.max_touches = 0;
                                                            g.gesture_moved = false;
                                                            g.two_mode = TwoFingerMode::Undecided;
                                                            g.three_start_mid = None;
                                                            g.three_fired_shortcut = false;
                                                        }
                                                    }
                                                    _ => {}
                                                }
                                                continue;
                                            }

                                            // Desktop mouse handling + ZoomArea box-select + Pan / middle-drag pan.
                                            match event.kind {
                                                PointerEventKind::Move => {
                                                    let mut g = gs.borrow_mut();
                                                    if g.middle_panning {
                                                        if let Some(prev) = g.drag_last {
                                                            let dvx = (event.position.x - prev.x)
                                                                / rw_px.max(1.0);
                                                            let dvy = (event.position.y - prev.y)
                                                                / rh_px.max(1.0);
                                                            let next = pan_region(reg, dvx, dvy);
                                                            rc.set(next);
                                                            pr_ptr.set(Some(next));
                                                            sync_cursor_to_zoom_center(&h, &cc, next);
                                                            let _ = commit_visible_region_to_host(
                                                                &h,
                                                                vw,
                                                                vh,
                                                                dw,
                                                                dh,
                                                                next,
                                                                dens_ptr.get(),
                                                            );
                                                            pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                        }
                                                        g.drag_last = Some(event.position);
                                                    } else if cur_tool == ViewerTool::ZoomArea {
                                                        if let Some(start) = g.drag_start {
                                                            let ((sx, sy), _) = map_pointer_in_view(
                                                                start.x, start.y, vw, vh, dw, dh, reg,
                                                            );
                                                            drag_st.set(Some((
                                                                sx.clamp(0.0, 1.0).min(vx.clamp(0.0, 1.0)),
                                                                sy.clamp(0.0, 1.0).min(vy.clamp(0.0, 1.0)),
                                                                sx.clamp(0.0, 1.0).max(vx.clamp(0.0, 1.0)),
                                                                sy.clamp(0.0, 1.0).max(vy.clamp(0.0, 1.0)),
                                                            )));
                                                        }
                                                    } else if cur_tool == ViewerTool::Pan {
                                                        if let Some(prev) = g.drag_last {
                                                            let dvx = (event.position.x - prev.x)
                                                                / rw_px.max(1.0);
                                                            let dvy = (event.position.y - prev.y)
                                                                / rh_px.max(1.0);
                                                            let next = pan_region(reg, dvx, dvy);
                                                            rc.set(next);
                                                            pr_ptr.set(Some(next));
                                                            sync_cursor_to_zoom_center(&h, &cc, next);
                                                            let _ = commit_visible_region_to_host(
                                                                &h,
                                                                vw,
                                                                vh,
                                                                dw,
                                                                dh,
                                                                next,
                                                                dens_ptr.get(),
                                                            );
                                                            pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                            g.drag_last = Some(event.position);
                                                        }
                                                    } else {
                                                        h.0.on_input(InputAction::PointerMoveAbs {
                                                            x: dx,
                                                            y: dy,
                                                        });
                                                    }
                                                }
                                                PointerEventKind::Down => {
                                                    if !kbd_open_ptr.get() {
                                                        let _ = vf_ptr.request_focus();
                                                    }
                                                    let mut g = gs.borrow_mut();
                                                    if cur_tool == ViewerTool::ZoomArea {
                                                        g.drag_start = Some(event.position);
                                                        let cvx = vx.clamp(0.0, 1.0);
                                                        let cvy = vy.clamp(0.0, 1.0);
                                                        drag_st.set(Some((cvx, cvy, cvx, cvy)));
                                                    } else if cur_tool == ViewerTool::Pan {
                                                        g.drag_last = Some(event.position);
                                                    } else {
                                                        h.0.on_input(InputAction::PointerButton {
                                                            button: MouseButton::Left,
                                                            pressed: true,
                                                            x: dx,
                                                            y: dy,
                                                        });
                                                    }
                                                }
                                                PointerEventKind::Up => {
                                                    let mut g = gs.borrow_mut();
                                                    if cur_tool == ViewerTool::ZoomArea {
                                                        if let Some(start) = g.drag_start.take() {
                                                            let ((sx, sy), _) = map_pointer_in_view(
                                                                start.x, start.y, vw, vh, dw, dh, reg,
                                                            );
                                                            let (x0, y0, x1, y1) = (
                                                                sx.clamp(0.0, 1.0).min(vx.clamp(0.0, 1.0)),
                                                                sy.clamp(0.0, 1.0).min(vy.clamp(0.0, 1.0)),
                                                                sx.clamp(0.0, 1.0).max(vx.clamp(0.0, 1.0)),
                                                                sy.clamp(0.0, 1.0).max(vy.clamp(0.0, 1.0)),
                                                            );
                                                            drag_st.set(None);
                                                            if x1 - x0 >= 0.04 && y1 - y0 >= 0.04 {
                                                                let next = sanitize_region(
                                                                    reg.0 + x0 * reg.2,
                                                                    reg.1 + y0 * reg.3,
                                                                    (x1 - x0) * reg.2,
                                                                    (y1 - y0) * reg.3,
                                                                );
                                                                rc.set(next);
                                                                pr_ptr.set(Some(next));
                                                                sync_cursor_to_zoom_center(&h, &cc, next);
                                                                let _ = commit_visible_region_to_host(
                                                                    &h,
                                                                    vw,
                                                                    vh,
                                                                    dw,
                                                                    dh,
                                                                    next,
                                                                    dens_ptr.get(),
                                                                );
                                                                pf_ptr.set(pf_ptr.get().wrapping_add(1));
                                                                tool_st.set(ViewerTool::Pointer);
                                                            }
                                                        }
                                                    } else if cur_tool == ViewerTool::Pan {
                                                        g.drag_last = None;
                                                    } else {
                                                        h.0.on_input(InputAction::PointerButton {
                                                            button: MouseButton::Left,
                                                            pressed: false,
                                                            x: dx,
                                                            y: dy,
                                                        });
                                                    }
                                                }
                                                PointerEventKind::ButtonDown(btn) => {
                                                    if !kbd_open_ptr.get() {
                                                        let _ = vf_ptr.request_focus();
                                                    }
                                                    if btn == PointerButton::Middle
                                                        && (reg.2 < 0.99
                                                            || reg.3 < 0.99
                                                            || reg.0.abs() > 0.002
                                                            || reg.1.abs() > 0.002)
                                                    {
                                                        let mut g = gs.borrow_mut();
                                                        g.middle_panning = true;
                                                        g.drag_last = Some(event.position);
                                                    } else {
                                                        h.0.on_input(InputAction::PointerButton {
                                                            button: map_mouse_button(btn),
                                                            pressed: true,
                                                            x: dx,
                                                            y: dy,
                                                        });
                                                    }
                                                }
                                                PointerEventKind::ButtonUp(btn) => {
                                                    if btn == PointerButton::Middle
                                                        && gs.borrow().middle_panning
                                                    {
                                                        let mut g = gs.borrow_mut();
                                                        g.middle_panning = false;
                                                        g.drag_last = None;
                                                    } else {
                                                        h.0.on_input(InputAction::PointerButton {
                                                            button: map_mouse_button(btn),
                                                            pressed: false,
                                                            x: dx,
                                                            y: dy,
                                                        });
                                                    }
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
                    let preview_gl = preview_region_canvas.clone();
                    let stream_reg_gl = stream_region_state.clone();
                    let stream_sz_gl = stream_frame_size_state.clone();
                    let view_sz_gl = view_size_state.clone();
                    // Draw-time lazy GraphicsLayer: always evaluates against the EXACT presented
                    // `stream_region_state` and `stream_frame_size_state` updated atomically inside
                    // `VideoSurfaceLayer` when a new frame presents — zero 1-frame flash and zero
                    // snap-back to 1.0x between SetRegion and the host's new cropped IDR!
                    let video_mod = Modifier::empty().fill_max_size().graphics_layer(move || {
                        let (vw_now, vh_now) = view_sz_gl.get();
                        let (sfw, sfh) = stream_sz_gl.get();
                        resolve_zoom_preview_layer(
                            vw_now,
                            vh_now,
                            sfw.max(1.0),
                            sfh.max(1.0),
                            stream_reg_gl.get(),
                            preview_gl.get(),
                        )
                    });
                    let on_presented = frame_presented_inner.clone();
                    let hw_frames = if state_canvas.using_hw_video {
                        host_canvas.0.video_frames()
                    } else {
                        None
                    };
                    let frame_vid = frame.clone();
                    Box(
                        video_mod,
                        BoxSpec::new().content_alignment(Alignment::CENTER),
                        move || {
                            if let Some(frames) = hw_frames.clone() {
                                VideoSurfaceLayer(frames, on_presented.clone());
                            } else if let Some(bmp) = frame_vid.clone() {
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
                                Text(
                                    "Waiting for first frame...",
                                    Modifier::empty(),
                                    text_style(14.0, Color::WHITE, false),
                                );
                            }
                        },
                    );

                    // Drag-to-zoom selection rectangle overlay.
                    if let Some((x0, y0, x1, y1)) = drag_rect.get() {
                        let (vw, vh) = view_size_canvas.with(|c| c.get());
                        let (ox, oy, rw, rh) = view_fit_rect(vw, vh, dw, dh, display_reg);
                        let rx = ox + x0 * rw;
                        let ry = oy + y0 * rh;
                        let rwidth = ((x1 - x0) * rw).max(2.0);
                        let rheight = ((y1 - y0) * rh).max(2.0);
                        Box(
                            Modifier::empty()
                                .offset(rx, ry)
                                .size(Size::new(rwidth, rheight))
                                .background(Color::rgba(0.24, 0.62, 1.0, 0.24))
                                .rounded_corners(4.0),
                            BoxSpec::new().content_alignment(Alignment::CENTER),
                            || {},
                        );
                    }

                    // High-contrast local cursor pointer ring projected through `display_reg` so it
                    // stays subpixel-accurate during active pinch and border overscroll.
                    if cursor.is_some() {
                        let (vw, vh) = view_size_canvas.with(|c| c.get());
                        let (ox, oy, rw, rh) = view_fit_rect(vw, vh, dw, dh, display_reg);
                        let (cx_disp, cy_disp) = cursor_cell_canvas.with(|c| c.get());
                        let sx = ox + ((cx_disp - display_reg.0) / display_reg.2.max(0.001)) * rw;
                        let sy = oy + ((cy_disp - display_reg.1) / display_reg.3.max(0.001)) * rh;
                        if sx >= -12.0 && sx <= vw + 12.0 && sy >= -12.0 && sy <= vh + 12.0 {
                            let dragging = gestures.with(|g| g.borrow().dragging_left);
                            let core_col = if dragging {
                                Color::rgba(0.28, 0.72, 1.0, 0.98)
                            } else {
                                Color::rgba(1.0, 1.0, 1.0, 0.96)
                            };
                            Box(
                                Modifier::empty()
                                    .offset(sx - 6.0, sy - 6.0)
                                    .size(Size::new(12.0, 12.0))
                                    .background(Color::rgba(0.05, 0.06, 0.08, 0.85))
                                    .rounded_corners(6.0),
                                BoxSpec::new().content_alignment(Alignment::CENTER),
                                move || {
                                    Box(
                                        Modifier::empty()
                                            .size(Size::new(8.0, 8.0))
                                            .background(core_col)
                                            .rounded_corners(4.0),
                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                        || {},
                                    );
                                },
                            );
                        }
                    }
                },
            );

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
                        let rc_outer = region_cell.with(Clone::clone);
                        let pr_outer = preview_region.clone();
                        let pf_outer = preview_fallback_gen.clone();
                        let vs_outer = view_size.with(Clone::clone);
                        let ds_outer = disp_size_cell.with(Clone::clone);
                        let dens_outer = density_cell.with(Clone::clone);
                        let cc_outer = cursor_cell.with(Clone::clone);
                        let tool_outer = tool.clone();
                        let kbd_outer = kbd_open.clone();
                        let kbd_st_outer = kbd_state;
                        let kf_outer = kbd_focus.clone();
                        let kbd_act_outer = kbd_action_outer.clone();
                        let vf_outer = viewer_focus.clone();
                        move || {
                            Column(
                                Modifier::empty()
                                    .background(hud_bg)
                                    .border(
                                        1.0,
                                        Color::rgba(0.24, 0.28, 0.36, 0.72),
                                        RoundedCornerShape::uniform(10.0),
                                    )
                                    .rounded_corners(10.0)
                                    .padding_symmetric(10.0, 7.0),
                                ColumnSpec::new()
                                    .vertical_arrangement(LinearArrangement::spaced_by(5.0))
                                    .horizontal_alignment(HorizontalAlignment::Start),
                                {
                                    let h = h.clone();
                                    let name = name.clone();
                                    let hv = hv.clone();
                                    let rc_mid = rc_outer.clone();
                                    let pr_mid = pr_outer.clone();
                                    let pf_mid = pf_outer.clone();
                                    let vs_mid = vs_outer.clone();
                                    let ds_mid = ds_outer.clone();
                                    let dens_mid = dens_outer.clone();
                                    let cc_mid = cc_outer.clone();
                                    let tool_mid = tool_outer.clone();
                                    let kbd_mid = kbd_outer.clone();
                                    let kbd_st_mid = kbd_st_outer;
                                    let kf_mid = kf_outer.clone();
                                    let kbd_act_mid = kbd_act_outer.clone();
                                    let vf_mid = vf_outer.clone();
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
                                                            "pipe:{:.1}ms  e2e:{:.1} (p95:{:.1})  RTT:{:.1}  {:.0}fps  {:.1}Mb",
                                                            s.pipeline_ms,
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
                                                let rc_hud = rc_mid.clone();
                                                let pr_hud = pr_mid.clone();
                                                let pf_hud = pf_mid.clone();
                                                let vs_hud = vs_mid.clone();
                                                let ds_hud = ds_mid.clone();
                                                let dens_hud = dens_mid.clone();
                                                let cc_hud = cc_mid.clone();
                                                let tool_hud = tool_mid.clone();
                                                let kbd_hud = kbd_mid.clone();
                                                move || {
                                                    Box(
                                                        Modifier::empty()
                                                            .background(if kbd_is_open {
                                                                accent
                                                            } else {
                                                                Color::rgba(0.22, 0.24, 0.30, 0.9)
                                                            })
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let kb = kbd_hud.clone();
                                                                move |_pt| kb.set(!kbd_is_open)
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        move || {
                                                            Text(
                                                                "Kbd",
                                                                Modifier::empty(),
                                                                text_style(10.0, Color::WHITE, kbd_is_open),
                                                            );
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(Color::rgba(0.22, 0.24, 0.30, 0.9))
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let ht = h.clone();
                                                                move |_pt| ht.0.on_take_clipboard()
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {
                                                            Text("Take", Modifier::empty(), text_style(10.0, Color::WHITE, false));
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(Color::rgba(0.22, 0.24, 0.30, 0.9))
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let hp = h.clone();
                                                                move |_pt| {
                                                                    let txt = ClipboardManager::default()
                                                                        .text()
                                                                        .unwrap_or_default();
                                                                    hp.0.on_paste_clipboard(txt);
                                                                }
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {
                                                            Text("Paste", Modifier::empty(), text_style(10.0, Color::WHITE, false));
                                                        },
                                                    );
                                                    // Zoom & gesture controls (true host-side ROI crop + mobile helpers)
                                                    Box(
                                                        Modifier::empty()
                                                            .background(Color::rgba(0.22, 0.24, 0.30, 0.9))
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let hz = h.clone();
                                                                let rc = rc_hud.clone();
                                                                let pr = pr_hud.clone();
                                                                let pf = pf_hud.clone();
                                                                let vs = vs_hud.clone();
                                                                let ds = ds_hud.clone();
                                                                let dens = dens_hud.clone();
                                                                let cc = cc_hud.clone();
                                                                move |_pt| {
                                                                    let reg = rc.get();
                                                                    let (vw, vh) = vs.get();
                                                                    let (dw, dh) = ds.get();
                                                                    let (cx, cy) = cc.get();
                                                                    let ax = ((cx - reg.0) / reg.2.max(0.01)).clamp(0.1, 0.9);
                                                                    let ay = ((cy - reg.1) / reg.3.max(0.01)).clamp(0.1, 0.9);
                                                                    let next = zoom_region_fill(
                                                                        reg,
                                                                        ax,
                                                                        ay,
                                                                        0.6667,
                                                                        dw / dh.max(1.0),
                                                                        vw / vh.max(1.0),
                                                                    );
                                                                    rc.set(next);
                                                                    pr.set(Some(next));
                                                                    sync_cursor_to_zoom_center(&hz, &cc, next);
                                                                    let _ = commit_visible_region_to_host(
                                                                        &hz,
                                                                        vw,
                                                                        vh,
                                                                        dw,
                                                                        dh,
                                                                        next,
                                                                        dens.get(),
                                                                    );
                                                                    pf.set(pf.get().wrapping_add(1));
                                                                }
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {
                                                            Text("-", Modifier::empty(), text_style(10.0, Color::WHITE, true));
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(if zoom_factor > 1.02 || is_overscrolled {
                                                                Color::rgba(0.18, 0.44, 0.66, 0.95)
                                                            } else {
                                                                Color::rgba(0.22, 0.24, 0.30, 0.9)
                                                            })
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let hz = h.clone();
                                                                let rc = rc_hud.clone();
                                                                let pr = pr_hud.clone();
                                                                let pf = pf_hud.clone();
                                                                let vs = vs_hud.clone();
                                                                let ds = ds_hud.clone();
                                                                let dens = dens_hud.clone();
                                                                let cc = cc_hud.clone();
                                                                let ts = tool_hud.clone();
                                                                move |_pt| {
                                                                    let reg = rc.get();
                                                                    let zoomed_or_shifted = reg.2 < 0.99
                                                                        || reg.3 < 0.99
                                                                        || reg.0.abs() > 0.005
                                                                        || reg.1.abs() > 0.005;
                                                                    let (vw, vh) = vs.get();
                                                                    let (dw, dh) = ds.get();
                                                                    let disp_a = dw / dh.max(1.0);
                                                                    let view_a = vw / vh.max(1.0);
                                                                    let next = if !zoomed_or_shifted && view_a < disp_a * 0.85 {
                                                                        // One-tap Fill: fill 100% of portrait phone screen height centered on cursor.
                                                                        let (cx, cy) = cc.get();
                                                                        let nw = (view_a / disp_a).clamp(0.08, 1.0);
                                                                        sanitize_region(cx - nw * 0.5, cy - 0.5, nw, 1.0)
                                                                    } else {
                                                                        (0.0, 0.0, 1.0, 1.0)
                                                                    };
                                                                    rc.set(next);
                                                                    pr.set(Some(next));
                                                                    sync_cursor_to_zoom_center(&hz, &cc, next);
                                                                    let _ = commit_visible_region_to_host(
                                                                        &hz,
                                                                        vw,
                                                                        vh,
                                                                        dw,
                                                                        dh,
                                                                        next,
                                                                        dens.get(),
                                                                    );
                                                                    pf.set(pf.get().wrapping_add(1));
                                                                    ts.set(ViewerTool::Pointer);
                                                                }
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        {
                                                            let vs_lbl = vs_hud.clone();
                                                            let ds_lbl = ds_hud.clone();
                                                            move || {
                                                                let (vw, vh) = vs_lbl.get();
                                                                let (dw, dh) = ds_lbl.get();
                                                                let lbl = if zoom_factor > 1.02 {
                                                                    format!("{zoom_factor:.1}x")
                                                                } else if is_overscrolled {
                                                                    "Reset".to_owned()
                                                                } else if (vw / vh.max(1.0)) < (dw / dh.max(1.0)) * 0.85 {
                                                                    "Fill".to_owned()
                                                                } else {
                                                                    "1.0x".to_owned()
                                                                };
                                                                Text(
                                                                    lbl,
                                                                    Modifier::empty(),
                                                                    text_style(10.0, Color::WHITE, zoom_factor > 1.02 || is_overscrolled),
                                                                );
                                                            }
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(Color::rgba(0.22, 0.24, 0.30, 0.9))
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let hz = h.clone();
                                                                let rc = rc_hud.clone();
                                                                let pr = pr_hud.clone();
                                                                let pf = pf_hud.clone();
                                                                let vs = vs_hud.clone();
                                                                let ds = ds_hud.clone();
                                                                let dens = dens_hud.clone();
                                                                let cc = cc_hud.clone();
                                                                move |_pt| {
                                                                    let reg = rc.get();
                                                                    let (vw, vh) = vs.get();
                                                                    let (dw, dh) = ds.get();
                                                                    let (cx, cy) = cc.get();
                                                                    let ax = ((cx - reg.0) / reg.2.max(0.01)).clamp(0.1, 0.9);
                                                                    let ay = ((cy - reg.1) / reg.3.max(0.01)).clamp(0.1, 0.9);
                                                                    let next = zoom_region_fill(
                                                                        reg,
                                                                        ax,
                                                                        ay,
                                                                        1.6,
                                                                        dw / dh.max(1.0),
                                                                        vw / vh.max(1.0),
                                                                    );
                                                                    rc.set(next);
                                                                    pr.set(Some(next));
                                                                    sync_cursor_to_zoom_center(&hz, &cc, next);
                                                                    let _ = commit_visible_region_to_host(
                                                                        &hz,
                                                                        vw,
                                                                        vh,
                                                                        dw,
                                                                        dh,
                                                                        next,
                                                                        dens.get(),
                                                                    );
                                                                    pf.set(pf.get().wrapping_add(1));
                                                                }
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {
                                                            Text("+", Modifier::empty(), text_style(10.0, Color::WHITE, true));
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(if active_tool == ViewerTool::ZoomArea {
                                                                accent
                                                            } else {
                                                                Color::rgba(0.22, 0.24, 0.30, 0.9)
                                                            })
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let ts = tool_hud.clone();
                                                                move |_pt| {
                                                                    ts.set(if active_tool == ViewerTool::ZoomArea {
                                                                        ViewerTool::Pointer
                                                                    } else {
                                                                        ViewerTool::ZoomArea
                                                                    });
                                                                }
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        move || {
                                                            Text(
                                                                "Area",
                                                                Modifier::empty(),
                                                                text_style(10.0, Color::WHITE, active_tool == ViewerTool::ZoomArea),
                                                            );
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(if active_tool == ViewerTool::Pan {
                                                                accent
                                                            } else {
                                                                Color::rgba(0.22, 0.24, 0.30, 0.9)
                                                            })
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let ts = tool_hud.clone();
                                                                move |_pt| {
                                                                    ts.set(if active_tool == ViewerTool::Pan {
                                                                        ViewerTool::Pointer
                                                                    } else {
                                                                        ViewerTool::Pan
                                                                    });
                                                                }
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        move || {
                                                            Text(
                                                                "Pan",
                                                                Modifier::empty(),
                                                                text_style(10.0, Color::WHITE, active_tool == ViewerTool::Pan),
                                                            );
                                                        },
                                                    );
                                                    Box(
                                                        Modifier::empty()
                                                            .background(Color::rgba(0.22, 0.24, 0.30, 0.9))
                                                            .rounded_corners(4.0)
                                                            .padding_symmetric(6.0, 3.0)
                                                            .clickable({
                                                                let hr = h.clone();
                                                                let cc = cc_hud.clone();
                                                                move |_pt| {
                                                                    let (rx, ry) = cc.get();
                                                                    hr.0.on_input(InputAction::PointerButton {
                                                                        button: MouseButton::Right,
                                                                        pressed: true,
                                                                        x: rx,
                                                                        y: ry,
                                                                    });
                                                                    hr.0.on_input(InputAction::PointerButton {
                                                                        button: MouseButton::Right,
                                                                        pressed: false,
                                                                        x: rx,
                                                                        y: ry,
                                                                    });
                                                                }
                                                            }),
                                                        BoxSpec::new().content_alignment(Alignment::CENTER),
                                                        || {
                                                            Text("R-Clk", Modifier::empty(), text_style(10.0, Color::WHITE, false));
                                                        },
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
                                                let cc_row = cc_mid.clone();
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
                                                    for (nav_lbl, nav_btn) in [
                                                        ("Back", MouseButton::Back),
                                                        ("Home", MouseButton::Middle),
                                                        ("Apps", MouseButton::Forward),
                                                    ] {
                                                        let hn = h.clone();
                                                        let cc = cc_row.clone();
                                                        Box(
                                                            Modifier::empty()
                                                                .background(Color::rgba(0.16, 0.22, 0.32, 0.92))
                                                                .rounded_corners(4.0)
                                                                .padding_symmetric(6.0, 3.0)
                                                                .clickable(move |_pt| {
                                                                    let (cx, cy) = cc.get();
                                                                    hn.0.on_input(InputAction::PointerButton {
                                                                        button: nav_btn,
                                                                        pressed: true,
                                                                        x: cx,
                                                                        y: cy,
                                                                    });
                                                                    hn.0.on_input(InputAction::PointerButton {
                                                                        button: nav_btn,
                                                                        pressed: false,
                                                                        x: cx,
                                                                        y: cy,
                                                                    });
                                                                }),
                                                            BoxSpec::new().content_alignment(Alignment::CENTER),
                                                            move || {
                                                                Text(
                                                                    nav_lbl,
                                                                    Modifier::empty(),
                                                                    text_style(10.0, cyan, false),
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
                                        if kbd_is_open {
                                            Row(
                                                Modifier::empty(),
                                                RowSpec::new()
                                                    .horizontal_arrangement(LinearArrangement::spaced_by(4.0))
                                                    .vertical_alignment(VerticalAlignment::CenterVertically),
                                                {
                                                    let h = h.clone();
                                                    let kb_st = kbd_st_mid;
                                                    let kf = kf_mid.clone();
                                                    let kb_act = kbd_act_mid.clone();
                                                    let kb_open = kbd_mid.clone();
                                                    let vf = vf_mid.clone();
                                                    move || {
                                                        BasicTextFieldWithOptions(
                                                            kb_st,
                                                            Modifier::empty()
                                                                .focus_requester(&kf)
                                                                .size(Size::new(78.0, 26.0))
                                                                .background(Color::rgba(0.10, 0.12, 0.16, 0.95))
                                                                .rounded_corners(4.0)
                                                                .padding_symmetric(5.0, 3.0),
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
                                                                on_keyboard_action: Some(kb_act.clone()),
                                                                ..BasicTextFieldOptions::default()
                                                            },
                                                        );
                                                        for (lbl, key, m) in [
                                                            ("Esc", DeskKey::Escape, 0u8),
                                                            ("Tab", DeskKey::Tab, 0u8),
                                                            ("Ret", DeskKey::Enter, 0u8),
                                                            ("Bksp", DeskKey::Backspace, 0u8),
                                                            ("^C", DeskKey::Char(b'c'), mods::CTRL),
                                                            ("CmdV", DeskKey::Char(b'v'), mods::META),
                                                        ] {
                                                            let hk = h.clone();
                                                            Box(
                                                                Modifier::empty()
                                                                    .background(Color::rgba(0.22, 0.24, 0.30, 0.9))
                                                                    .rounded_corners(4.0)
                                                                    .padding_symmetric(5.0, 3.0)
                                                                    .clickable(move |_pt| {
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
                                                                    }),
                                                                BoxSpec::new().content_alignment(Alignment::CENTER),
                                                                move || {
                                                                    Text(lbl, Modifier::empty(), text_style(10.0, Color::WHITE, false));
                                                                },
                                                            );
                                                        }
                                                        let ko = kb_open.clone();
                                                        let vf2 = vf.clone();
                                                        Box(
                                                            Modifier::empty()
                                                                .background(accent)
                                                                .rounded_corners(4.0)
                                                                .padding_symmetric(6.0, 3.0)
                                                                .clickable(move |_pt| {
                                                                    ko.set(false);
                                                                    let _ = vf2.request_focus();
                                                                }),
                                                            BoxSpec::new().content_alignment(Alignment::CENTER),
                                                            || {
                                                                Text("Done", Modifier::empty(), text_style(10.0, Color::WHITE, true));
                                                            },
                                                        );
                                                    }
                                                },
                                            );
                                        }
                                    }
                                },
                            );
                        }
                    },
                );
            } else {
                let e2e_ms = state.stats.total_e2e_ms;
                let collapsed_col = if e2e_ms <= 0.05 {
                    Color::WHITE
                } else if e2e_ms < 8.0 {
                    green
                } else if e2e_ms < 20.0 {
                    cyan
                } else {
                    warn
                };
                let collapsed_lbl = if e2e_ms > 0.05 {
                    format!("HUD  •  {e2e_ms:.1} ms")
                } else {
                    "HUD".to_owned()
                };
                Box(
                    Modifier::empty()
                        .padding_symmetric(10.0, top_pad)
                        .background(Color::rgba(0.05, 0.06, 0.08, 0.78))
                        .border(
                            1.0,
                            Color::rgba(0.24, 0.28, 0.36, 0.72),
                            RoundedCornerShape::uniform(8.0),
                        )
                        .rounded_corners(8.0)
                        .padding_symmetric(10.0, 5.0)
                        .clickable({
                            let hv = hud_visible.clone();
                            move |_pt| hv.set(true)
                        }),
                    BoxSpec::new().content_alignment(Alignment::CENTER),
                    move || {
                        Text(
                            collapsed_lbl.clone(),
                            Modifier::empty(),
                            text_style(10.5, collapsed_col, true),
                        );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portrait_phone_zoom_fills_full_screen_at_square_pixels() {
        let disp_aspect = 16.0 / 9.0;
        let view_aspect = 440.0 / 956.0;
        // Zooming in 4x on a portrait phone must expand vertical fraction to match full phone height
        // so the resulting ROI aspect equals the phone screen's aspect ratio (zero letterboxing).
        let r = zoom_region_fill((0.0, 0.0, 1.0, 1.0), 0.5, 0.5, 4.0, disp_aspect, view_aspect);
        let roi_aspect = (r.2 * disp_aspect) / r.3;
        assert!(
            (roi_aspect - view_aspect).abs() < 0.02,
            "expected roi_aspect≈{view_aspect:.3}, got {roi_aspect:.3} for {r:?}"
        );
        // Zooming deeper (8x) keeps filling 100% of the portrait screen height & width.
        let r2 = zoom_region_fill(r, 0.5, 0.5, 2.0, disp_aspect, view_aspect);
        let roi_aspect2 = (r2.2 * disp_aspect) / r2.3;
        assert!(
            (roi_aspect2 - view_aspect).abs() < 0.02,
            "expected deep zoom roi_aspect≈{view_aspect:.3}, got {roi_aspect2:.3} for {r2:?}"
        );
    }

    #[test]
    fn two_finger_pinch_wins_reliably_over_scroll_and_promotes() {
        let m0 = Point { x: 200.0, y: 400.0 };
        // Slight midpoint drift while spreading fingers 14 dp -> must recognize Pinch immediately.
        assert_eq!(
            classify_two_finger(
                TwoFingerMode::Undecided,
                120.0,
                134.0,
                m0,
                Point { x: 208.0, y: 406.0 }
            ),
            TwoFingerMode::Pinch
        );
        // Parallel 2-finger drag (20 dp travel, 2 dp spread) -> Scroll.
        assert_eq!(
            classify_two_finger(
                TwoFingerMode::Undecided,
                120.0,
                122.0,
                m0,
                Point { x: 200.0, y: 420.0 }
            ),
            TwoFingerMode::Scroll
        );
        // Spreading fingers after Scroll started promotes cleanly to Pinch.
        assert_eq!(
            classify_two_finger(
                TwoFingerMode::Scroll,
                120.0,
                155.0,
                m0,
                Point { x: 200.0, y: 425.0 }
            ),
            TwoFingerMode::Pinch
        );
    }

    #[test]
    fn trackpad_gain_stays_precise_and_never_overshoots_normal_finger_moves() {
        assert!(trackpad_gain(1.0) < 0.80);
        assert!((trackpad_gain(12.0) - 1.0).abs() < 0.001);
        assert!(trackpad_gain(100.0) <= 1.351);
    }

    #[test]
    fn soft_kbd_diff_handles_typing_backspace_replacements_and_unicode() {
        let seed = soft_kbd_seed();
        // Normal incremental typing without resetting the buffer.
        let s1 = format!("{seed}h");
        assert_eq!(diff_soft_kbd(&seed, &s1), (0, "h".into()));
        let s2 = format!("{seed}hi");
        assert_eq!(diff_soft_kbd(&s1, &s2), (0, "i".into()));
        // Backspace deletes typed char.
        assert_eq!(diff_soft_kbd(&s2, &s1), (1, String::new()));
        // Backspace past typed text into sentinel buffer still emits Backspace with zero reset.
        let shorter_seed = "\u{200B}".repeat(SOFT_KBD_SENTINEL_COUNT - 1);
        assert_eq!(diff_soft_kbd(&seed, &shorter_seed), (1, String::new()));
        // Autocorrect / glide replacement ("teh" -> "the") emits 2 Backspaces + "he".
        let teh = format!("{seed}teh");
        let the = format!("{seed}the");
        assert_eq!(diff_soft_kbd(&teh, &the), (2, "he".into()));
        // Cyrillic + emoji multi-byte insert.
        let ru = format!("{seed}Привет 🚀");
        assert_eq!(diff_soft_kbd(&seed, &ru), (0, "Привет 🚀".into()));
        assert_eq!(diff_soft_kbd(&ru, &format!("{seed}Привет ")), (1, String::new()));
    }

    #[test]
    fn zoom_preview_layer_centers_subregion_and_matches_2x_scale() {
        // 16:9 viewport (1600x900) viewing 16:9 full host frame (1920x1080), zooming 2x into center.
        let layer_center = compute_zoom_preview_layer(
            1600.0,
            900.0,
            1920.0,
            1080.0,
            (0.0, 0.0, 1.0, 1.0),
            (0.25, 0.25, 0.5, 0.5),
        );
        assert!((layer_center.scale - 2.0).abs() < 0.001);
        assert!(layer_center.translation_x.abs() < 0.01);
        assert!(layer_center.translation_y.abs() < 0.01);

        // Zooming 2x into top-left quadrant (0, 0, 0.5, 0.5): source center is (400, 225),
        // viewport center is (800, 450), so translation = (400*2, 225*2) = (800, 450).
        let layer_tl = compute_zoom_preview_layer(
            1600.0,
            900.0,
            1920.0,
            1080.0,
            (0.0, 0.0, 1.0, 1.0),
            (0.0, 0.0, 0.5, 0.5),
        );
        assert!((layer_tl.scale - 2.0).abs() < 0.001);
        assert!((layer_tl.translation_x - 800.0).abs() < 0.1);
        assert!((layer_tl.translation_y - 450.0).abs() < 0.1);
    }

    #[test]
    fn zoom_preview_holds_transform_until_stream_region_catches_up() {
        let full = (0.0, 0.0, 1.0, 1.0);
        let zoomed = (0.25, 0.25, 0.5, 0.5);

        // Immediately after lifting fingers (SetRegion in flight): `stream_reg` is still `full`
        // while `preview_reg` is `Some(zoomed)` -> MUST hold exact 2.0x scale (zero jump-back!).
        let pending = resolve_zoom_preview_layer(1600.0, 900.0, 1920.0, 1080.0, full, Some(zoomed));
        assert!((pending.scale - 2.0).abs() < 0.001);

        // On the exact VSync the cropped frame presents (`stream_reg == zoomed`), transform drops
        // cleanly to identity (1.0x, 0 translation).
        let landed = resolve_zoom_preview_layer(1600.0, 900.0, 960.0, 540.0, zoomed, Some(zoomed));
        assert!((landed.scale - 1.0).abs() < 0.001);
        assert!(landed.translation_x.abs() < 0.01);
        assert!(landed.translation_y.abs() < 0.01);
    }

    #[test]
    fn iphone_keyboard_adjusts_canvas_cleanly_above_keyboard() {
        // Keyboard closed: full iPhone 17 Pro Max portrait canvas.
        assert_eq!(
            compute_canvas_size_above_keyboard(440.0, 956.0, 0.0),
            (440.0, 956.0)
        );
        // Keyboard open in portrait (336 dp): canvas sits directly on top of keyboard (620 dp).
        assert_eq!(
            compute_canvas_size_above_keyboard(440.0, 956.0, 336.0),
            (440.0, 620.0)
        );
        // Keyboard open in landscape (220 dp on 440 dp height): canvas sits cleanly above (220 dp).
        assert_eq!(
            compute_canvas_size_above_keyboard(956.0, 440.0, 220.0),
            (956.0, 220.0)
        );
        // Oversized inset on compact screen still preserves at least 140 dp usable canvas.
        assert_eq!(
            compute_canvas_size_above_keyboard(375.0, 400.0, 350.0),
            (375.0, 140.0)
        );
    }

    #[test]
    fn overscroll_allows_pulling_mac_systembar_below_iphone_hud_and_keeps_pointer_exact() {
        // iPhone 17 Pro Max portrait (440x956) zoomed into top of 16:9 Mac display (1920x1080).
        let zoomed_top = (0.25, 0.0, 0.25, 0.96);
        // Drag down 30% of viewport height -> pulls Mac top menu bar cleanly below status bar & HUD!
        let pulled = pan_region(zoomed_top, 0.0, 0.30);
        assert!(
            pulled.1 < -0.25,
            "panning down past top border must yield negative view y, got {pulled:?}"
        );
        // Clamped host capture stays strictly inside [0, 1] x [0, 1].
        let host_crop = clamp_region_to_display(pulled);
        assert!(host_crop.0 >= 0.0 && host_crop.1 >= 0.0);
        assert!(host_crop.0 + host_crop.2 <= 1.0001 && host_crop.1 + host_crop.3 <= 1.0001);

        // Even after host delivers the exact cropped `host_crop` frame, `resolve_zoom_preview_layer`
        // keeps positioning it at the overscrolled offset (non-zero positive translation_y)!
        let stream_fw = host_crop.2 * 1920.0;
        let stream_fh = host_crop.3 * 1080.0;
        let layer = resolve_zoom_preview_layer(
            440.0,
            956.0,
            stream_fw,
            stream_fh,
            host_crop,
            Some(pulled),
        );
        assert!(
            layer.translation_y > 100.0,
            "overscrolled Mac top bar must shift downward on screen, got ty={}",
            layer.translation_y
        );

        // Clicking on the lowered Mac top menu bar maps to exact Mac display y == 0.0.
        let (ox, oy, rw, rh) = view_fit_rect(440.0, 956.0, 1920.0, 1080.0, pulled);
        let mac_top_y_dp = oy + ((0.0 - pulled.1) / pulled.3) * rh;
        assert!(
            mac_top_y_dp > 250.0,
            "Mac system bar should sit cleanly below iPhone status bar & HUD (~160 dp), got {mac_top_y_dp:.1} dp"
        );
        let (_, (dx, dy)) =
            map_pointer_in_view(ox + rw * 0.5, mac_top_y_dp, 440.0, 956.0, 1920.0, 1080.0, pulled);
        assert!((dx - 0.375).abs() < 0.01);
        assert!(dy.abs() < 0.001, "click on lowered Mac menu bar must hit y=0, got {dy}");
    }

    #[test]
    fn cursor_auto_pan_pulls_mac_menubar_below_top_hud_clearance() {
        let zoomed = (0.25, 0.0, 0.25, 0.50);
        // Moving cursor to top of Mac (ny = 0.0) with 160 dp top HUD clearance pulls `ry < 0`.
        let next = auto_pan_region_for_cursor(zoomed, 0.35, 0.0, 0.0, 956.0, 160.0);
        assert!(
            next.1 < -0.05,
            "cursor at Mac top edge must pull view below HUD clearance, got {next:?}"
        );
        let mac_top_y_dp = ((0.0 - next.1) / next.3) * 956.0;
        assert!(
            mac_top_y_dp >= 159.0,
            "Mac top edge must clear 160 dp HUD bar, got {mac_top_y_dp:.1} dp"
        );
    }

    #[test]
    fn live_pinch_commits_without_waiting_for_finger_release() {
        let initial = (0.0, 0.0, 1.0, 1.0);
        let mid = (0.2, 0.2, 0.5, 0.5);
        // Before 150 ms cadence -> wait for local GPU preview.
        assert!(!should_commit_live_zoom(
            Some(initial),
            Some(Duration::from_millis(80)),
            mid,
            Duration::from_millis(150),
        ));
        // At >= 150 ms while fingers are still down -> immediately commits new crop to host!
        assert!(should_commit_live_zoom(
            Some(initial),
            Some(Duration::from_millis(155)),
            mid,
            Duration::from_millis(150),
        ));
        // Identical crop already sent -> no redundant SetRegion.
        assert!(!should_commit_live_zoom(
            Some(mid),
            Some(Duration::from_millis(200)),
            mid,
            Duration::from_millis(150),
        ));
    }

    #[test]
    fn zoom_out_to_full_screen_recenters_cleanly() {
        let overscrolled = (0.10, -0.20, 0.60, 0.80);
        let full = zoom_region_fill(overscrolled, 0.5, 0.5, 0.4, 16.0 / 9.0, 440.0 / 956.0);
        assert_eq!(full, (0.0, 0.0, 1.0, 1.0));
    }

    #[test]
    fn zoom_center_cursor_tracks_zoom_center_and_clamps_overscrolled_menubar() {
        assert_eq!(zoom_center_cursor((0.20, 0.30, 0.40, 0.40)), (0.40, 0.50));
        // Pulling Mac top menu bar to screen center (y = -0.25, h = 0.50 -> center y = 0.0):
        assert_eq!(zoom_center_cursor((0.20, -0.25, 0.40, 0.50)), (0.40, 0.0));
        // Pulling even further down (center y = -0.05) clamps cleanly onto Mac menu bar (y = 0.0):
        assert_eq!(zoom_center_cursor((0.20, -0.30, 0.40, 0.50)), (0.40, 0.0));
    }

    #[test]
    fn keyboard_open_keeps_full_canvas_width_when_zoomed_and_restores_on_close() {
        // Portrait iPhone 17 Pro Max (440x956) zoomed in Fill mode (16:9 Mac -> rw=0.2588, rh=1.0).
        let zoomed_full_h = (0.37, 0.0, 0.2588, 1.0);
        // Keyboard opens -> canvas becomes 440x620: horizontal span `rw` MUST stay unchanged
        // while `rh` shrinks to match 440/620 so fitted video stays 100% of 440 dp width!
        let above_kbd = adapt_region_for_viewport_resize(
            zoomed_full_h,
            440.0,
            956.0,
            440.0,
            620.0,
            3840.0,
            2160.0,
            0.5,
        )
        .expect("zoomed region must adapt vertically when keyboard opens");
        assert!((above_kbd.2 - zoomed_full_h.2).abs() < 0.001);
        let (_, _, fitted_w, fitted_h) =
            view_fit_rect(440.0, 620.0, 3840.0, 2160.0, above_kbd);
        assert!(
            (fitted_w - 440.0).abs() < 1.0 && (fitted_h - 620.0).abs() < 2.0,
            "adapted region must fill full 440x620 canvas above keyboard, got {fitted_w:.1}x{fitted_h:.1}"
        );

        // Keyboard closes -> restores full 440x956 height!
        let restored = adapt_region_for_viewport_resize(
            above_kbd,
            440.0,
            620.0,
            440.0,
            956.0,
            3840.0,
            2160.0,
            0.5,
        )
        .expect("zoomed region must expand back when keyboard closes");
        assert!((restored.3 - 1.0).abs() < 0.02);

        // Unzoomed 1.0x full screen stays full desktop above keyboard.
        assert!(
            adapt_region_for_viewport_resize(
                (0.0, 0.0, 1.0, 1.0),
                440.0,
                956.0,
                440.0,
                620.0,
                3840.0,
                2160.0,
                0.5,
            )
            .is_none()
        );
    }

    #[test]
    fn visible_stream_viewport_px_matches_exact_on_screen_pixels_including_overscroll_and_keyboard()
    {
        // iPhone 17 Pro Max (440x956 dp @ 3x = 1320x2868 px) viewing 16:9 Mac at 1.0x:
        // visible video box is 440 x 247.5 dp -> exact 1320 x 743 physical px!
        let (w_full, h_full) = compute_visible_stream_viewport_px_for_platform(
            440.0,
            956.0,
            3840.0,
            2160.0,
            (0.0, 0.0, 1.0, 1.0),
            3.0,
            true,
        );
        assert_eq!((w_full, h_full), (1320, 743));

        // Zoomed above-keyboard (440x620 @ 3x): visible crop fills 1320x1860 physical px!
        let above_kbd = (0.37, 0.17, 0.2588, 0.6485);
        let (w_kbd, h_kbd) = compute_visible_stream_viewport_px_for_platform(
            440.0,
            620.0,
            3840.0,
            2160.0,
            above_kbd,
            3.0,
            true,
        );
        assert!((w_kbd as i32 - 1320).abs() <= 4 && (h_kbd as i32 - 1860).abs() <= 4);

        // Overscrolled 50% down (only bottom half of viewport shows Mac): requests half height!
        let overscrolled = (0.37, -0.50, 0.2588, 1.0);
        let (w_ov, h_ov) = compute_visible_stream_viewport_px_for_platform(
            440.0,
            956.0,
            3840.0,
            2160.0,
            overscrolled,
            3.0,
            true,
        );
        assert_eq!(w_ov, 1320);
        assert!((h_ov as i32 - 1434).abs() <= 8, "got {w_ov}x{h_ov}");

        // Desktop viewers supersample 2x for 4:2:0 chroma crispness and stay locked to native
        // resolution across normal window sizes (zero blurry 360p/744p downscale or resize storms).
        assert_eq!(
            compute_visible_stream_viewport_px_for_platform(
                1590.0,
                928.0,
                3200.0,
                1800.0,
                (0.0, 0.0, 1.0, 1.0),
                1.0,
                false,
            ),
            (3200, 1800)
        );
        assert_eq!(
            compute_visible_stream_viewport_px_for_platform(
                640.0,
                480.0,
                3200.0,
                1800.0,
                (0.0, 0.0, 1.0, 1.0),
                1.0,
                false,
            ),
            (3200, 1800)
        );
        assert_eq!(
            compute_visible_stream_viewport_px_for_platform(
                640.0,
                480.0,
                3840.0,
                2160.0,
                (0.0, 0.0, 1.0, 1.0),
                1.0,
                false,
            ),
            (2560, 1440)
        );
        assert_eq!(
            compute_visible_stream_viewport_px_for_platform(
                1590.0,
                928.0,
                3840.0,
                2160.0,
                (0.0, 0.0, 1.0, 1.0),
                1.0,
                false,
            ),
            (3840, 2160)
        );
    }
}
