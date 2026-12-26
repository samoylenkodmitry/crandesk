//! iOS ReplayKit Broadcast Upload Extension host backend.
//!
//! Receives zero-copy hardware `VideoToolbox` HEVC frames (or RGBA frames for `CodecMode::Tiles`
//! viewers like CranOS bare metal) from `RPBroadcastSampleHandler`, and routes remote mouse,
//! drag, scroll, and keyboard input to a LAN `crandesk-bt-hid` Bluetooth HID bridge (< 10 ms).

use crate::{
    CapturedFrame, CursorBitmapData, CursorCapturer, InputInjector, PreEncodedVideo, ScreenCapturer,
};
use crandesk_proto::discovery::local_candidates;
use crandesk_proto::message::{DisplayInfo, InputAction, WireVideoCodec};
use crandesk_proto::now_ns;
use crandesk_proto::wire::CursorPos;
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const HID_BRIDGE_PORT: u16 = 9971;
const HID_MAGIC: [u8; 4] = *b"CRHD";
const KIND_HID_QUERY: u8 = 1;
const KIND_HID_ANSWER: u8 = 2;
const KIND_HID_INPUT: u8 = 3;

pub type RequestKeyframeCb = extern "C" fn();
pub type SetVideoModeCb = extern "C" fn(bool);

enum IosFrame {
    Video {
        codec: WireVideoCodec,
        is_key: bool,
        width: u32,
        height: u32,
        annex_b: Vec<u8>,
        t_capture_ns: u64,
    },
    Rgba {
        width: u32,
        height: u32,
        stride: usize,
        pixels: Vec<u8>,
        t_capture_ns: u64,
    },
}

struct IosBridgeInner {
    display: DisplayInfo,
    frame_queue: VecDeque<IosFrame>,
    cursor_x: i32,
    cursor_y: i32,
    cursor_seq: u32,
    cursor_dirty: bool,
    on_request_kf: Option<RequestKeyframeCb>,
    on_set_video_mode: Option<SetVideoModeCb>,
    explicit_hid_bridge: Option<SocketAddr>,
    viewer_ip: Option<IpAddr>,
    discovered_hid_bridge: Option<SocketAddr>,
}

struct IosBridge {
    inner: Mutex<IosBridgeInner>,
    frame_cv: Condvar,
}

static BRIDGE: OnceLock<Arc<IosBridge>> = OnceLock::new();

fn bridge() -> &'static Arc<IosBridge> {
    BRIDGE.get_or_init(|| {
        Arc::new(IosBridge {
            inner: Mutex::new(IosBridgeInner {
                display: DisplayInfo {
                    index: 0,
                    name: "iPhone".into(),
                    width: 1170,
                    height: 2532,
                    refresh_hz: 60,
                    scale_milli: 3000,
                    primary: true,
                },
                frame_queue: VecDeque::with_capacity(8),
                cursor_x: 585,
                cursor_y: 1266,
                cursor_seq: 0,
                cursor_dirty: false,
                on_request_kf: None,
                on_set_video_mode: None,
                explicit_hid_bridge: None,
                viewer_ip: None,
                discovered_hid_bridge: None,
            }),
            frame_cv: Condvar::new(),
        })
    })
}

pub fn register_callbacks(
    on_request_kf: Option<RequestKeyframeCb>,
    on_set_video_mode: Option<SetVideoModeCb>,
    hid_bridge: Option<SocketAddr>,
) {
    let mut inner = bridge().inner.lock();
    inner.on_request_kf = on_request_kf;
    inner.on_set_video_mode = on_set_video_mode;
    inner.explicit_hid_bridge = hid_bridge;
}

pub fn note_viewer_ip(ip: IpAddr) {
    bridge().inner.lock().viewer_ip = Some(ip);
}

pub fn active_hid_bridge() -> Option<SocketAddr> {
    let inner = bridge().inner.lock();
    inner.explicit_hid_bridge.or(inner.discovered_hid_bridge)
}

pub fn update_display_info(width: u32, height: u32, refresh_hz: u32) {
    let mut inner = bridge().inner.lock();
    inner.display.width = width.max(16);
    inner.display.height = height.max(16);
    inner.display.refresh_hz = refresh_hz.clamp(30, 120);
}

pub fn push_video_frame(
    codec: WireVideoCodec,
    is_key: bool,
    width: u32,
    height: u32,
    annex_b: Vec<u8>,
    t_capture_ns: u64,
) {
    let b = bridge();
    let mut inner = b.inner.lock();
    if is_key {
        inner.frame_queue.clear();
    } else if inner.frame_queue.len() >= 12 {
        // Keep ReplayKit extension RAM strictly bounded well below iOS's 50 MB limit.
        inner.frame_queue.clear();
        let cb = inner.on_request_kf;
        drop(inner);
        if let Some(f) = cb {
            f();
        }
        return;
    }
    inner.frame_queue.push_back(IosFrame::Video {
        codec,
        is_key,
        width,
        height,
        annex_b,
        t_capture_ns: if t_capture_ns == 0 { now_ns() } else { t_capture_ns },
    });
    b.frame_cv.notify_one();
}

pub fn push_rgba_frame(
    width: u32,
    height: u32,
    stride: usize,
    pixels: Vec<u8>,
    t_capture_ns: u64,
) {
    let b = bridge();
    let mut inner = b.inner.lock();
    inner.frame_queue.clear();
    inner.frame_queue.push_back(IosFrame::Rgba {
        width,
        height,
        stride,
        pixels,
        t_capture_ns: if t_capture_ns == 0 { now_ns() } else { t_capture_ns },
    });
    b.frame_cv.notify_one();
}

pub fn open_backend() -> Result<
    (
        Box<dyn ScreenCapturer>,
        Box<dyn InputInjector>,
        Box<dyn CursorCapturer>,
    ),
    String,
> {
    Ok((
        Box::new(IosCapturer),
        Box::new(IosInput::new()),
        Box::new(IosCursor),
    ))
}

struct IosCapturer;

impl ScreenCapturer for IosCapturer {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![bridge().inner.lock().display.clone()]
    }

    fn select_display(&mut self, _index: u8) -> Result<(), String> {
        Ok(())
    }

    fn set_prefer_yuv(&mut self, yuv: bool) {
        if let Some(cb) = bridge().inner.lock().on_set_video_mode {
            cb(yuv);
        }
    }

    fn request_keyframe(&mut self) {
        if let Some(cb) = bridge().inner.lock().on_request_kf {
            cb();
        }
    }

    fn request_static_capture(&mut self) {
        self.request_keyframe();
    }

    fn capture(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, String> {
        let b = bridge();
        let mut inner = b.inner.lock();
        if inner.frame_queue.is_empty() {
            let _ = b.frame_cv.wait_for(&mut inner, timeout);
        }
        let Some(frame) = inner.frame_queue.pop_front() else {
            return Ok(None);
        };
        drop(inner);
        match frame {
            IosFrame::Video {
                codec,
                is_key,
                width,
                height,
                annex_b,
                t_capture_ns,
            } => Ok(Some(CapturedFrame {
                width,
                height,
                target_width: width,
                target_height: height,
                stride: width as usize * 4,
                is_bgra: true,
                pixels: Vec::new(),
                pre_encoded: Some(PreEncodedVideo {
                    codec,
                    is_key,
                    annex_b,
                }),
                damage_rects: None,
                cursor_baked: false,
                t_capture_ns,
                region_tag: 1,
                force_idr: false,
            })),
            IosFrame::Rgba {
                width,
                height,
                stride,
                pixels,
                t_capture_ns,
            } => Ok(Some(CapturedFrame {
                width,
                height,
                target_width: width,
                target_height: height,
                stride,
                is_bgra: true,
                pixels,
                pre_encoded: None,
                damage_rects: None,
                cursor_baked: false,
                t_capture_ns,
                region_tag: 1,
                force_idr: false,
            })),
        }
    }
}

struct IosInput {
    udp: Option<UdpSocket>,
    bridge_addr: Option<SocketAddr>,
    last_probe: Instant,
}

impl IosInput {
    fn new() -> Self {
        let udp = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).ok();
        if let Some(ref u) = udp {
            let _ = u.set_broadcast(true);
            let _ = u.set_nonblocking(true);
        }
        let explicit = bridge().inner.lock().explicit_hid_bridge;
        Self {
            udp,
            bridge_addr: explicit,
            last_probe: Instant::now() - Duration::from_secs(10),
        }
    }

    fn ensure_bridge(&mut self) -> Option<SocketAddr> {
        if let Some(addr) = self.bridge_addr {
            // Re-probe periodically in the background if a new bridge appeared.
            return Some(addr);
        }
        let udp = self.udp.as_ref()?;
        let mut buf = [0u8; 64];
        while let Ok((n, src)) = udp.recv_from(&mut buf) {
            if n >= 5 && buf[0..4] == HID_MAGIC && buf[4] == KIND_HID_ANSWER {
                let found = SocketAddr::new(src.ip(), HID_BRIDGE_PORT);
                self.bridge_addr = Some(found);
                bridge().inner.lock().discovered_hid_bridge = Some(found);
                log::info!("iOS host discovered Bluetooth HID bridge at {found}");
                return Some(found);
            }
        }
        if self.last_probe.elapsed() >= Duration::from_secs(2) {
            self.last_probe = Instant::now();
            let q = [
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
            // iOS Wi-Fi often drops limited broadcast `255.255.255.255`; send directed `/24`
            // subnet broadcasts for every local IPv4 interface plus direct unicast to the viewer.
            for cand in local_candidates(HID_BRIDGE_PORT) {
                if let IpAddr::V4(v4) = cand.ip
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
            if let Some(IpAddr::V4(vip)) = bridge().inner.lock().viewer_ip
                && !vip.is_loopback()
            {
                let vaddr = SocketAddr::V4(SocketAddrV4::new(vip, HID_BRIDGE_PORT));
                if !targets.contains(&vaddr) {
                    targets.push(vaddr);
                }
            }
            for t in targets {
                let _ = udp.send_to(&q, t);
            }
        }
        None
    }
}

impl InputInjector for IosInput {
    fn inject(&mut self, action: &InputAction, display: &DisplayInfo) {
        match action {
            InputAction::PointerMoveAbs { x, y }
            | InputAction::PointerButton { x, y, .. }
            | InputAction::PointerDragStart { x, y, .. } => {
                let mut inner = bridge().inner.lock();
                inner.cursor_x = (x.clamp(0.0, 1.0) * display.width.max(1) as f32).round() as i32;
                inner.cursor_y = (y.clamp(0.0, 1.0) * display.height.max(1) as f32).round() as i32;
                inner.cursor_dirty = true;
            }
            _ => {}
        }
        let Some(dst) = self.ensure_bridge() else {
            return;
        };
        let Some(ref udp) = self.udp else {
            return;
        };
        if let Ok(body) = postcard::to_allocvec(action) {
            let mut pkt = Vec::with_capacity(5 + body.len());
            pkt.extend_from_slice(&HID_MAGIC);
            pkt.push(KIND_HID_INPUT);
            pkt.extend_from_slice(&body);
            let _ = udp.send_to(&pkt, dst);
        }
    }
}

struct IosCursor;

impl CursorCapturer for IosCursor {
    fn poll(&mut self, _display: &DisplayInfo) -> Option<(CursorPos, Option<CursorBitmapData>)> {
        let mut inner = bridge().inner.lock();
        if !inner.cursor_dirty {
            return None;
        }
        inner.cursor_dirty = false;
        inner.cursor_seq = inner.cursor_seq.wrapping_add(1);
        Some((
            CursorPos {
                seq: inner.cursor_seq,
                x: inner.cursor_x,
                y: inner.cursor_y,
                cursor_id: 0,
                visible: true,
                t_host_ns: now_ns(),
            },
            None,
        ))
    }
}
