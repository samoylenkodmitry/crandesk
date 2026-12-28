//! In-process Linux hardware video encoder (`hevc_nvenc` / `h264_nvenc` / `hevc_vaapi` /
//! `h264_vaapi`) loaded dynamically from `libavcodec` + `libavutil` via `dlopen`.
//!
//! Compared with spawning an `ffmpeg` CLI subprocess over POSIX pipes, in-process encoding:
//! - Eliminates 50 MB/frame raw-BGRA pipe writes and FFmpeg CLI's 1-frame filtergraph delay,
//! - Eliminates raw Annex-B pipe-silence drain sleeps (every `AVPacket` is one exact AU),
//! - Forces instant 0 ms hardware IDR keyframes via `AVFrame::pict_type = AV_PICTURE_TYPE_I`
//!   instead of killing and respawning a subprocess (150–500 ms stall),
//! - Pipelines BGRA->YUV conversion + GPU encode asynchronously on a dedicated worker thread,
//! - Supports 8-bit 4:2:0 (`nv12`), 10-bit 4:2:0 (`p010le`), and true 4:4:4 (`yuv444p` / `vuyx`).

#![cfg(target_os = "linux")]

use crate::{
    CapturedFrame, EncodedVideoMeta, EncodedVideoUnit, RecoveryRequest, VideoEncoder,
    VideoOutputSink, VideoProfile,
};
use crandesk_proto::message::WireVideoCodec;
use crandesk_proto::now_ns;
use parking_lot::{Condvar, Mutex};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

const AV_PIX_FMT_NONE: c_int = -1;
const AV_NOPTS_VALUE: i64 = i64::MIN;
const AV_OPT_SEARCH_CHILDREN: c_int = 1;
const AV_PICTURE_TYPE_NONE: c_int = 0;
const AV_PICTURE_TYPE_I: c_int = 1;
const AV_PKT_FLAG_KEY: c_int = 0x0001;
const AVCOL_RANGE_JPEG: i64 = 2;
const AVCOL_SPC_BT709: i64 = 1;
const AVCOL_PRI_BT709: i64 = 1;
const AVCOL_TRC_BT709: i64 = 1;
const AVERROR_EOF: c_int = -(i32::from_le_bytes(*b"EOF "));

#[repr(C)]
#[derive(Clone, Copy)]
struct AvRational {
    num: c_int,
    den: c_int,
}

#[repr(C)]
struct AvOption {
    name: *const c_char,
    help: *const c_char,
    offset: c_int,
}

#[repr(C)]
struct AvBufferRef {
    _buffer: *mut c_void,
    data: *mut u8,
}

/// ABI-stable prefix of `AVPacket` across FFmpeg 5, 6, 7, 8, and 9.
#[repr(C)]
struct AvPacketHead {
    buf: *mut c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: c_int,
    stream_index: c_int,
    flags: c_int,
}

/// ABI-stable prefix of `AVFrame` across FFmpeg 5, 6, 7, 8, and 9.
#[repr(C)]
struct AvFrameHead {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
    pict_type: c_int,
}

#[derive(Clone, Copy)]
struct AvPixelFormats {
    vaapi: c_int,
    nv12: c_int,
    p010le: c_int,
    yuv444p: c_int,
    vuyx: c_int,
}

#[derive(Clone, Copy)]
struct AvOffsets {
    ctx_hw_frames_ctx: usize,
    frame_pts: usize,
}

struct AvApi {
    _libavutil: *mut c_void,
    _libavcodec: *mut c_void,
    av_frame_alloc: unsafe extern "C" fn() -> *mut c_void,
    av_frame_free: unsafe extern "C" fn(*mut *mut c_void),
    av_frame_unref: unsafe extern "C" fn(*mut c_void),
    av_frame_get_buffer: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    av_frame_is_writable: unsafe extern "C" fn(*mut c_void) -> c_int,
    av_buffer_ref: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    av_buffer_unref: unsafe extern "C" fn(*mut *mut c_void),
    av_hwdevice_ctx_create:
        unsafe extern "C" fn(*mut *mut c_void, c_int, *const c_char, *mut c_void, c_int) -> c_int,
    av_hwframe_ctx_alloc: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    av_hwframe_ctx_init: unsafe extern "C" fn(*mut c_void) -> c_int,
    av_hwframe_get_buffer: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
    av_hwframe_transfer_data: unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int,
    av_opt_set: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int,
    av_opt_set_int: unsafe extern "C" fn(*mut c_void, *const c_char, i64, c_int) -> c_int,
    av_opt_set_image_size:
        unsafe extern "C" fn(*mut c_void, *const c_char, c_int, c_int, c_int) -> c_int,
    av_opt_set_pixel_fmt: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, c_int) -> c_int,
    av_opt_set_q: unsafe extern "C" fn(*mut c_void, *const c_char, AvRational, c_int) -> c_int,
    avcodec_find_encoder_by_name: unsafe extern "C" fn(*const c_char) -> *const c_void,
    avcodec_alloc_context3: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    avcodec_free_context: unsafe extern "C" fn(*mut *mut c_void),
    avcodec_open2: unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int,
    avcodec_send_frame: unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int,
    avcodec_receive_packet: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    av_packet_alloc: unsafe extern "C" fn() -> *mut c_void,
    av_packet_free: unsafe extern "C" fn(*mut *mut c_void),
    av_packet_unref: unsafe extern "C" fn(*mut c_void),
    vaapi_device_type: c_int,
    pix_fmts: AvPixelFormats,
    offsets: AvOffsets,
}

unsafe impl Send for AvApi {}
unsafe impl Sync for AvApi {}

static AV_API: OnceLock<Option<AvApi>> = OnceLock::new();

fn av_api() -> Option<&'static AvApi> {
    AV_API.get_or_init(load_av_api).as_ref()
}

unsafe fn open_any(names: &[&CStr]) -> Option<*mut c_void> {
    for name in names {
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !handle.is_null() {
            return Some(handle);
        }
    }
    None
}

unsafe fn load_sym<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
    let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { std::mem::transmute_copy(&ptr) })
}

fn load_av_api() -> Option<AvApi> {
    const PAIRS: [(&CStr, &CStr); 7] = [
        (c"libavcodec.so.63", c"libavutil.so.61"),
        (c"libavcodec.so.62", c"libavutil.so.60"),
        (c"libavcodec.so.61", c"libavutil.so.59"),
        (c"libavcodec.so.60", c"libavutil.so.58"),
        (c"libavcodec.so.59", c"libavutil.so.57"),
        (c"libavcodec.so.58", c"libavutil.so.56"),
        (c"libavcodec.so", c"libavutil.so"),
    ];
    for (codec_so, util_so) in PAIRS {
        let (codec_lib, util_lib) = unsafe {
            let Some(u) = open_any(&[util_so]) else {
                continue;
            };
            let Some(c) = open_any(&[codec_so]) else {
                libc::dlclose(u);
                continue;
            };
            (c, u)
        };
        if let Some(api) = load_symbols(codec_lib, util_lib) {
            return Some(api);
        }
        unsafe {
            libc::dlclose(codec_lib);
            libc::dlclose(util_lib);
        }
    }
    None
}

fn load_symbols(codec_lib: *mut c_void, util_lib: *mut c_void) -> Option<AvApi> {
    unsafe {
        let av_frame_alloc: unsafe extern "C" fn() -> *mut c_void =
            load_sym(util_lib, c"av_frame_alloc")?;
        let av_frame_free: unsafe extern "C" fn(*mut *mut c_void) =
            load_sym(util_lib, c"av_frame_free")?;
        let av_frame_unref: unsafe extern "C" fn(*mut c_void) =
            load_sym(util_lib, c"av_frame_unref")?;
        let av_frame_get_buffer: unsafe extern "C" fn(*mut c_void, c_int) -> c_int =
            load_sym(util_lib, c"av_frame_get_buffer")?;
        let av_frame_is_writable: unsafe extern "C" fn(*mut c_void) -> c_int =
            load_sym(util_lib, c"av_frame_is_writable")?;
        let av_buffer_ref: unsafe extern "C" fn(*mut c_void) -> *mut c_void =
            load_sym(util_lib, c"av_buffer_ref")?;
        let av_buffer_unref: unsafe extern "C" fn(*mut *mut c_void) =
            load_sym(util_lib, c"av_buffer_unref")?;
        let av_hwdevice_find_type_by_name: unsafe extern "C" fn(*const c_char) -> c_int =
            load_sym(util_lib, c"av_hwdevice_find_type_by_name")?;
        let av_hwdevice_ctx_create: unsafe extern "C" fn(
            *mut *mut c_void,
            c_int,
            *const c_char,
            *mut c_void,
            c_int,
        ) -> c_int = load_sym(util_lib, c"av_hwdevice_ctx_create")?;
        let av_hwframe_ctx_alloc: unsafe extern "C" fn(*mut c_void) -> *mut c_void =
            load_sym(util_lib, c"av_hwframe_ctx_alloc")?;
        let av_hwframe_ctx_init: unsafe extern "C" fn(*mut c_void) -> c_int =
            load_sym(util_lib, c"av_hwframe_ctx_init")?;
        let av_hwframe_get_buffer: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int =
            load_sym(util_lib, c"av_hwframe_get_buffer")?;
        let av_hwframe_transfer_data: unsafe extern "C" fn(
            *mut c_void,
            *const c_void,
            c_int,
        ) -> c_int = load_sym(util_lib, c"av_hwframe_transfer_data")?;
        let av_get_pix_fmt: unsafe extern "C" fn(*const c_char) -> c_int =
            load_sym(util_lib, c"av_get_pix_fmt")?;
        let av_opt_find: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            *const c_char,
            c_int,
            c_int,
        ) -> *const AvOption = load_sym(util_lib, c"av_opt_find")?;
        let av_opt_set: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            *const c_char,
            c_int,
        ) -> c_int = load_sym(util_lib, c"av_opt_set")?;
        let av_opt_set_int: unsafe extern "C" fn(*mut c_void, *const c_char, i64, c_int) -> c_int =
            load_sym(util_lib, c"av_opt_set_int")?;
        let av_opt_set_image_size: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            c_int,
            c_int,
            c_int,
        ) -> c_int = load_sym(util_lib, c"av_opt_set_image_size")?;
        let av_opt_set_pixel_fmt: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            c_int,
            c_int,
        ) -> c_int = load_sym(util_lib, c"av_opt_set_pixel_fmt")?;
        let av_opt_set_q: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            AvRational,
            c_int,
        ) -> c_int = load_sym(util_lib, c"av_opt_set_q")?;

        let avcodec_find_encoder_by_name: unsafe extern "C" fn(*const c_char) -> *const c_void =
            load_sym(codec_lib, c"avcodec_find_encoder_by_name")?;
        let avcodec_alloc_context3: unsafe extern "C" fn(*const c_void) -> *mut c_void =
            load_sym(codec_lib, c"avcodec_alloc_context3")?;
        let avcodec_free_context: unsafe extern "C" fn(*mut *mut c_void) =
            load_sym(codec_lib, c"avcodec_free_context")?;
        let avcodec_open2: unsafe extern "C" fn(
            *mut c_void,
            *const c_void,
            *mut *mut c_void,
        ) -> c_int = load_sym(codec_lib, c"avcodec_open2")?;
        let avcodec_send_frame: unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int =
            load_sym(codec_lib, c"avcodec_send_frame")?;
        let avcodec_receive_packet: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int =
            load_sym(codec_lib, c"avcodec_receive_packet")?;
        let av_packet_alloc: unsafe extern "C" fn() -> *mut c_void =
            load_sym(codec_lib, c"av_packet_alloc")?;
        let av_packet_free: unsafe extern "C" fn(*mut *mut c_void) =
            load_sym(codec_lib, c"av_packet_free")?;
        let av_packet_unref: unsafe extern "C" fn(*mut c_void) =
            load_sym(codec_lib, c"av_packet_unref")?;

        // Probe ABI offsets on temporary allocated objects.
        let mut tmp_ctx = avcodec_alloc_context3(ptr::null());
        if tmp_ctx.is_null() {
            return None;
        }
        let hwaccel_opt = av_opt_find(tmp_ctx, c"hwaccel_flags".as_ptr(), ptr::null(), 0, 0);
        // Contiguous block in `AVCodecContext` across FFmpeg 5..9:
        // `AVBufferRef *hw_frames_ctx; AVBufferRef *hw_device_ctx; int hwaccel_flags;`
        let ctx_hw_frames_ctx = (!hwaccel_opt.is_null())
            .then(|| usize::try_from((*hwaccel_opt).offset).ok())
            .flatten()
            .and_then(|off| off.checked_sub(2 * size_of::<*mut c_void>()));
        avcodec_free_context(&mut tmp_ctx);

        let mut tmp_frame = av_frame_alloc();
        if tmp_frame.is_null() {
            return None;
        }
        let qwords = std::slice::from_raw_parts(tmp_frame.cast::<i64>(), 40);
        let frame_pts = (15..qwords.len())
            .find(|&idx| qwords[idx] == AV_NOPTS_VALUE)
            .map(|idx| idx * size_of::<i64>());
        av_frame_free(&mut tmp_frame);

        let pix_fmts = AvPixelFormats {
            vaapi: av_get_pix_fmt(c"vaapi".as_ptr()),
            nv12: av_get_pix_fmt(c"nv12".as_ptr()),
            p010le: av_get_pix_fmt(c"p010le".as_ptr()),
            yuv444p: av_get_pix_fmt(c"yuv444p".as_ptr()),
            vuyx: av_get_pix_fmt(c"vuyx".as_ptr()),
        };
        let vaapi_device_type = av_hwdevice_find_type_by_name(c"vaapi".as_ptr());

        Some(AvApi {
            _libavutil: util_lib,
            _libavcodec: codec_lib,
            av_frame_alloc,
            av_frame_free,
            av_frame_unref,
            av_frame_get_buffer,
            av_frame_is_writable,
            av_buffer_ref,
            av_buffer_unref,
            av_hwdevice_ctx_create,
            av_hwframe_ctx_alloc,
            av_hwframe_ctx_init,
            av_hwframe_get_buffer,
            av_hwframe_transfer_data,
            av_opt_set,
            av_opt_set_int,
            av_opt_set_image_size,
            av_opt_set_pixel_fmt,
            av_opt_set_q,
            avcodec_find_encoder_by_name,
            avcodec_alloc_context3,
            avcodec_free_context,
            avcodec_open2,
            avcodec_send_frame,
            avcodec_receive_packet,
            av_packet_alloc,
            av_packet_free,
            av_packet_unref,
            vaapi_device_type,
            pix_fmts,
            offsets: AvOffsets {
                ctx_hw_frames_ctx: ctx_hw_frames_ctx?,
                frame_pts: frame_pts?,
            },
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwInputFormat {
    Nv12,
    P010Le,
    Yuv444P,
    Vuyx,
}

impl SwInputFormat {
    fn av_pix_fmt(self, pf: &AvPixelFormats) -> c_int {
        match self {
            Self::Nv12 => pf.nv12,
            Self::P010Le => pf.p010le,
            Self::Yuv444P => pf.yuv444p,
            Self::Vuyx => pf.vuyx,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::P010Le => "p010le",
            Self::Yuv444P => "yuv444p",
            Self::Vuyx => "vuyx",
        }
    }
}

struct LavcSession {
    av: &'static AvApi,
    ctx: *mut c_void,
    hw_device_ctx: *mut c_void,
    hw_frames_ctx: *mut c_void,
    sw_frame: *mut c_void,
    hw_frame: *mut c_void,
    pkt: *mut c_void,
    sw_fmt: SwInputFormat,
    width: u32,
    height: u32,
    pts: i64,
    sw_frame_initialized: bool,
    cached_x_map_src_w: u32,
    x_map: Vec<(usize, usize, u32)>,
    backend_name: &'static str,
}

unsafe impl Send for LavcSession {}

impl Drop for LavcSession {
    fn drop(&mut self) {
        unsafe {
            (self.av.av_packet_free)(&mut self.pkt);
            (self.av.av_frame_free)(&mut self.sw_frame);
            if !self.hw_frame.is_null() {
                (self.av.av_frame_free)(&mut self.hw_frame);
            }
            (self.av.avcodec_free_context)(&mut self.ctx);
            if !self.hw_frames_ctx.is_null() {
                (self.av.av_buffer_unref)(&mut self.hw_frames_ctx);
            }
            if !self.hw_device_ctx.is_null() {
                (self.av.av_buffer_unref)(&mut self.hw_device_ctx);
            }
        }
    }
}

impl LavcSession {
    fn open(
        codec: WireVideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
        profile: VideoProfile,
    ) -> Result<Self, String> {
        let av = av_api().ok_or_else(|| "libavcodec/libavutil unavailable".to_string())?;
        let has_nvidia = Path::new("/dev/nvidia0").exists() || Path::new("/dev/nvidiactl").exists();
        let has_dri = Path::new("/dev/dri/renderD128").exists();

        // Build fallback ladder from requested profile down to universal 8-bit 4:2:0.
        let profile_ladder: Vec<VideoProfile> = match (codec, profile) {
            (WireVideoCodec::Hevc, VideoProfile::Yuv444_8) => {
                vec![VideoProfile::Yuv444_8, VideoProfile::Yuv420_10, VideoProfile::Yuv420_8]
            }
            (WireVideoCodec::Hevc, VideoProfile::Yuv420_10) => {
                vec![VideoProfile::Yuv420_10, VideoProfile::Yuv420_8]
            }
            _ => vec![VideoProfile::Yuv420_8],
        };

        let mut last_err = String::from("no hardware encoder opened");
        if has_nvidia {
            for &prof in &profile_ladder {
                match Self::open_nvenc(av, codec, width, height, fps, bitrate_bps, prof) {
                    Ok(s) => return Ok(s),
                    Err(e) => {
                        log::debug!("lavc nvenc ({codec:?}, {prof:?}) failed: {e}");
                        last_err = e;
                    }
                }
            }
        }
        if has_dri && av.vaapi_device_type >= 0 && av.pix_fmts.vaapi != AV_PIX_FMT_NONE {
            for &prof in &profile_ladder {
                for low_power in [true, false] {
                    match Self::open_vaapi(av, codec, width, height, fps, bitrate_bps, prof, low_power)
                    {
                        Ok(s) => return Ok(s),
                        Err(e) => {
                            log::debug!(
                                "lavc vaapi(lp={low_power}) ({codec:?}, {prof:?}) failed: {e}"
                            );
                            last_err = e;
                        }
                    }
                }
            }
        }
        Err(last_err)
    }

    fn open_nvenc(
        av: &'static AvApi,
        codec: WireVideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
        profile: VideoProfile,
    ) -> Result<Self, String> {
        let (enc_name, sw_fmt, nv_profile) = match (codec, profile) {
            (WireVideoCodec::Hevc, VideoProfile::Yuv444_8) => {
                (c"hevc_nvenc", SwInputFormat::Yuv444P, Some(c"rext"))
            }
            (WireVideoCodec::Hevc, VideoProfile::Yuv420_10) => {
                (c"hevc_nvenc", SwInputFormat::P010Le, Some(c"main10"))
            }
            (WireVideoCodec::Hevc, VideoProfile::Yuv420_8) => {
                (c"hevc_nvenc", SwInputFormat::Nv12, Some(c"main"))
            }
            (WireVideoCodec::H264, _) => (c"h264_nvenc", SwInputFormat::Nv12, Some(c"high")),
        };
        let av_fmt = sw_fmt.av_pix_fmt(&av.pix_fmts);
        if av_fmt == AV_PIX_FMT_NONE {
            return Err(format!("pixel format {} unavailable", sw_fmt.label()));
        }
        unsafe {
            let av_codec = (av.avcodec_find_encoder_by_name)(enc_name.as_ptr());
            if av_codec.is_null() {
                return Err(format!("encoder {:?} not found", enc_name));
            }
            let mut ctx = (av.avcodec_alloc_context3)(av_codec);
            if ctx.is_null() {
                return Err("avcodec_alloc_context3 failed".into());
            }
            let fps_i = fps.clamp(1, 240) as c_int;
            let br_i = bitrate_bps.clamp(500_000, 160_000_000) as i64;
            let _ = (av.av_opt_set_image_size)(
                ctx,
                c"video_size".as_ptr(),
                width as c_int,
                height as c_int,
                0,
            );
            let _ = (av.av_opt_set_pixel_fmt)(ctx, c"pixel_format".as_ptr(), av_fmt, 0);
            let _ = (av.av_opt_set_q)(
                ctx,
                c"time_base".as_ptr(),
                AvRational { num: 1, den: fps_i },
                0,
            );
            let _ = (av.av_opt_set_int)(ctx, c"b".as_ptr(), br_i, 0);
            let _ = (av.av_opt_set_int)(ctx, c"bf".as_ptr(), 0, 0);
            let _ = (av.av_opt_set_int)(ctx, c"g".as_ptr(), 600, 0);
            let _ = (av.av_opt_set_int)(ctx, c"color_range".as_ptr(), AVCOL_RANGE_JPEG, 0);
            let _ = (av.av_opt_set_int)(ctx, c"colorspace".as_ptr(), AVCOL_SPC_BT709, 0);
            let _ = (av.av_opt_set_int)(ctx, c"color_primaries".as_ptr(), AVCOL_PRI_BT709, 0);
            let _ = (av.av_opt_set_int)(ctx, c"color_trc".as_ptr(), AVCOL_TRC_BT709, 0);

            let cq_str = std::env::var("CRANDESK_NVENC_CQ").unwrap_or_else(|_| "16".to_string());
            let cq_c = CString::new(cq_str).unwrap_or_else(|_| CString::new("16").unwrap());
            let preset_str =
                std::env::var("CRANDESK_NVENC_PRESET").unwrap_or_else(|_| "p1".to_string());
            let preset_c = CString::new(preset_str).unwrap_or_else(|_| CString::new("p1").unwrap());
            let _ = (av.av_opt_set)(
                ctx,
                c"preset".as_ptr(),
                preset_c.as_ptr(),
                AV_OPT_SEARCH_CHILDREN,
            );
            let _ = (av.av_opt_set)(ctx, c"tune".as_ptr(), c"ull".as_ptr(), AV_OPT_SEARCH_CHILDREN);
            let _ = (av.av_opt_set)(
                ctx,
                c"zerolatency".as_ptr(),
                c"1".as_ptr(),
                AV_OPT_SEARCH_CHILDREN,
            );
            let _ = (av.av_opt_set)(ctx, c"delay".as_ptr(), c"0".as_ptr(), AV_OPT_SEARCH_CHILDREN);
            let _ = (av.av_opt_set)(ctx, c"rc".as_ptr(), c"vbr".as_ptr(), AV_OPT_SEARCH_CHILDREN);
            let _ = (av.av_opt_set)(ctx, c"cq".as_ptr(), cq_c.as_ptr(), AV_OPT_SEARCH_CHILDREN);
            let _ = (av.av_opt_set)(
                ctx,
                c"spatial-aq".as_ptr(),
                c"1".as_ptr(),
                AV_OPT_SEARCH_CHILDREN,
            );
            let _ = (av.av_opt_set)(
                ctx,
                c"forced-idr".as_ptr(),
                c"1".as_ptr(),
                AV_OPT_SEARCH_CHILDREN,
            );
            if let Some(p) = nv_profile {
                let _ = (av.av_opt_set)(ctx, c"profile".as_ptr(), p.as_ptr(), AV_OPT_SEARCH_CHILDREN);
            }

            let rc = (av.avcodec_open2)(ctx, av_codec, ptr::null_mut());
            if rc < 0 {
                (av.avcodec_free_context)(&mut ctx);
                return Err(format!("avcodec_open2({enc_name:?}, {}) = {rc}", sw_fmt.label()));
            }
            let sw_frame = (av.av_frame_alloc)();
            let pkt = (av.av_packet_alloc)();
            if sw_frame.is_null() || pkt.is_null() {
                if !sw_frame.is_null() {
                    let mut f = sw_frame;
                    (av.av_frame_free)(&mut f);
                }
                if !pkt.is_null() {
                    let mut p = pkt;
                    (av.av_packet_free)(&mut p);
                }
                (av.avcodec_free_context)(&mut ctx);
                return Err("alloc frame/packet failed".into());
            }
            let head = &mut *sw_frame.cast::<AvFrameHead>();
            head.format = av_fmt;
            head.width = width as c_int;
            head.height = height as c_int;
            if (av.av_frame_get_buffer)(sw_frame, 32) < 0 {
                let mut f = sw_frame;
                let mut p = pkt;
                (av.av_frame_free)(&mut f);
                (av.av_packet_free)(&mut p);
                (av.avcodec_free_context)(&mut ctx);
                return Err("av_frame_get_buffer failed".into());
            }
            Ok(Self {
                av,
                ctx,
                hw_device_ctx: ptr::null_mut(),
                hw_frames_ctx: ptr::null_mut(),
                sw_frame,
                hw_frame: ptr::null_mut(),
                pkt,
                sw_fmt,
                width,
                height,
                pts: 0,
                sw_frame_initialized: false,
                cached_x_map_src_w: 0,
                x_map: Vec::new(),
                backend_name: "lavc_nvenc",
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_vaapi(
        av: &'static AvApi,
        codec: WireVideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
        profile: VideoProfile,
        low_power: bool,
    ) -> Result<Self, String> {
        let (enc_name, sw_fmt) = match (codec, profile) {
            (WireVideoCodec::Hevc, VideoProfile::Yuv444_8) => (c"hevc_vaapi", SwInputFormat::Vuyx),
            (WireVideoCodec::Hevc, VideoProfile::Yuv420_10) => {
                (c"hevc_vaapi", SwInputFormat::P010Le)
            }
            (WireVideoCodec::Hevc, VideoProfile::Yuv420_8) => (c"hevc_vaapi", SwInputFormat::Nv12),
            (WireVideoCodec::H264, _) => (c"h264_vaapi", SwInputFormat::Nv12),
        };
        let av_sw_fmt = sw_fmt.av_pix_fmt(&av.pix_fmts);
        if av_sw_fmt == AV_PIX_FMT_NONE {
            return Err(format!("vaapi pixel format {} unavailable", sw_fmt.label()));
        }
        unsafe {
            let av_codec = (av.avcodec_find_encoder_by_name)(enc_name.as_ptr());
            if av_codec.is_null() {
                return Err(format!("encoder {enc_name:?} not found"));
            }
            let mut hw_dev: *mut c_void = ptr::null_mut();
            let dev_rc = (av.av_hwdevice_ctx_create)(
                &mut hw_dev,
                av.vaapi_device_type,
                c"/dev/dri/renderD128".as_ptr(),
                ptr::null_mut(),
                0,
            );
            if dev_rc < 0 || hw_dev.is_null() {
                return Err(format!("av_hwdevice_ctx_create(vaapi) = {dev_rc}"));
            }
            let mut hw_frames = (av.av_hwframe_ctx_alloc)(hw_dev);
            if hw_frames.is_null() {
                (av.av_buffer_unref)(&mut hw_dev);
                return Err("av_hwframe_ctx_alloc failed".into());
            }
            // Locate `format` / `sw_format` inside `AVHWFramesContext` by finding the initialized
            // `(AV_PIX_FMT_NONE, AV_PIX_FMT_NONE)` pair (`initial_pool_size` precedes `format`).
            let fc_data = (*hw_frames.cast::<AvBufferRef>()).data;
            let ints = std::slice::from_raw_parts_mut(fc_data.cast::<c_int>(), 32);
            let Some(fmt_idx) = (8..26).find(|&i| ints[i] == AV_PIX_FMT_NONE && ints[i + 1] == AV_PIX_FMT_NONE) else {
                (av.av_buffer_unref)(&mut hw_frames);
                (av.av_buffer_unref)(&mut hw_dev);
                return Err("could not probe AVHWFramesContext layout".into());
            };
            ints[fmt_idx - 1] = 4; // initial_pool_size
            ints[fmt_idx] = av.pix_fmts.vaapi; // format
            ints[fmt_idx + 1] = av_sw_fmt; // sw_format
            ints[fmt_idx + 2] = width as c_int; // width
            ints[fmt_idx + 3] = height as c_int; // height
            if (av.av_hwframe_ctx_init)(hw_frames) < 0 {
                (av.av_buffer_unref)(&mut hw_frames);
                (av.av_buffer_unref)(&mut hw_dev);
                return Err(format!("av_hwframe_ctx_init({}) failed", sw_fmt.label()));
            }

            let mut ctx = (av.avcodec_alloc_context3)(av_codec);
            if ctx.is_null() {
                (av.av_buffer_unref)(&mut hw_frames);
                (av.av_buffer_unref)(&mut hw_dev);
                return Err("avcodec_alloc_context3 failed".into());
            }
            let fps_i = fps.clamp(1, 240) as c_int;
            let br_i = bitrate_bps.clamp(500_000, 160_000_000) as i64;
            let _ = (av.av_opt_set_image_size)(
                ctx,
                c"video_size".as_ptr(),
                width as c_int,
                height as c_int,
                0,
            );
            let _ = (av.av_opt_set_pixel_fmt)(ctx, c"pixel_format".as_ptr(), av.pix_fmts.vaapi, 0);
            let _ = (av.av_opt_set_q)(
                ctx,
                c"time_base".as_ptr(),
                AvRational { num: 1, den: fps_i },
                0,
            );
            let _ = (av.av_opt_set_int)(ctx, c"b".as_ptr(), br_i, 0);
            let _ = (av.av_opt_set_int)(ctx, c"bf".as_ptr(), 0, 0);
            let _ = (av.av_opt_set_int)(ctx, c"g".as_ptr(), 600, 0);
            let _ = (av.av_opt_set_int)(ctx, c"color_range".as_ptr(), AVCOL_RANGE_JPEG, 0);
            let _ = (av.av_opt_set_int)(ctx, c"colorspace".as_ptr(), AVCOL_SPC_BT709, 0);
            let _ = (av.av_opt_set_int)(ctx, c"color_primaries".as_ptr(), AVCOL_PRI_BT709, 0);
            let _ = (av.av_opt_set_int)(ctx, c"color_trc".as_ptr(), AVCOL_TRC_BT709, 0);

            // Attach `ctx->hw_frames_ctx = av_buffer_ref(hw_frames)`.
            let frames_ref = (av.av_buffer_ref)(hw_frames);
            if frames_ref.is_null() {
                (av.avcodec_free_context)(&mut ctx);
                (av.av_buffer_unref)(&mut hw_frames);
                (av.av_buffer_unref)(&mut hw_dev);
                return Err("av_buffer_ref(hw_frames) failed".into());
            }
            let ctx_frames_slot = ctx
                .cast::<u8>()
                .add(av.offsets.ctx_hw_frames_ctx)
                .cast::<*mut c_void>();
            *ctx_frames_slot = frames_ref;

            let qp_str = std::env::var("CRANDESK_VAAPI_QP").unwrap_or_else(|_| "16".to_string());
            let qp_c = CString::new(qp_str).unwrap_or_else(|_| CString::new("16").unwrap());
            let _ = (av.av_opt_set)(
                ctx,
                c"low_power".as_ptr(),
                if low_power { c"1".as_ptr() } else { c"0".as_ptr() },
                AV_OPT_SEARCH_CHILDREN,
            );
            let _ = (av.av_opt_set)(
                ctx,
                c"compression_level".as_ptr(),
                c"7".as_ptr(),
                AV_OPT_SEARCH_CHILDREN,
            );
            let _ = (av.av_opt_set)(
                ctx,
                c"async_depth".as_ptr(),
                c"1".as_ptr(),
                AV_OPT_SEARCH_CHILDREN,
            );
            let _ = (av.av_opt_set)(
                ctx,
                c"rc_mode".as_ptr(),
                c"CQP".as_ptr(),
                AV_OPT_SEARCH_CHILDREN,
            );
            let _ = (av.av_opt_set)(ctx, c"qp".as_ptr(), qp_c.as_ptr(), AV_OPT_SEARCH_CHILDREN);

            let rc = (av.avcodec_open2)(ctx, av_codec, ptr::null_mut());
            if rc < 0 {
                (av.avcodec_free_context)(&mut ctx);
                (av.av_buffer_unref)(&mut hw_frames);
                (av.av_buffer_unref)(&mut hw_dev);
                return Err(format!("avcodec_open2({enc_name:?}, {}) = {rc}", sw_fmt.label()));
            }
            let sw_frame = (av.av_frame_alloc)();
            let hw_frame = (av.av_frame_alloc)();
            let pkt = (av.av_packet_alloc)();
            if sw_frame.is_null() || hw_frame.is_null() || pkt.is_null() {
                if !sw_frame.is_null() {
                    let mut f = sw_frame;
                    (av.av_frame_free)(&mut f);
                }
                if !hw_frame.is_null() {
                    let mut f = hw_frame;
                    (av.av_frame_free)(&mut f);
                }
                if !pkt.is_null() {
                    let mut p = pkt;
                    (av.av_packet_free)(&mut p);
                }
                (av.avcodec_free_context)(&mut ctx);
                (av.av_buffer_unref)(&mut hw_frames);
                (av.av_buffer_unref)(&mut hw_dev);
                return Err("alloc vaapi frames/packet failed".into());
            }
            let head = &mut *sw_frame.cast::<AvFrameHead>();
            head.format = av_sw_fmt;
            head.width = width as c_int;
            head.height = height as c_int;
            if (av.av_frame_get_buffer)(sw_frame, 32) < 0 {
                let mut f1 = sw_frame;
                let mut f2 = hw_frame;
                let mut p = pkt;
                (av.av_frame_free)(&mut f1);
                (av.av_frame_free)(&mut f2);
                (av.av_packet_free)(&mut p);
                (av.avcodec_free_context)(&mut ctx);
                (av.av_buffer_unref)(&mut hw_frames);
                (av.av_buffer_unref)(&mut hw_dev);
                return Err("av_frame_get_buffer(vaapi sw) failed".into());
            }
            Ok(Self {
                av,
                ctx,
                hw_device_ctx: hw_dev,
                hw_frames_ctx: hw_frames,
                sw_frame,
                hw_frame,
                pkt,
                sw_fmt,
                width,
                height,
                pts: 0,
                sw_frame_initialized: false,
                cached_x_map_src_w: 0,
                x_map: Vec::new(),
                backend_name: if low_power { "lavc_vaapi_lp" } else { "lavc_vaapi" },
            })
        }
    }

    fn set_bitrate(&mut self, bitrate_bps: u64) {
        let br_i = bitrate_bps.clamp(1_000_000, 160_000_000) as i64;
        unsafe {
            let _ = (self.av.av_opt_set_int)(self.ctx, c"b".as_ptr(), br_i, 0);
            let _ = (self.av.av_opt_set_int)(self.ctx, c"maxrate".as_ptr(), br_i, 0);
        }
    }

    fn encode_bgra(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        src_stride: usize,
        dirty_y: Option<(u32, u32)>,
        force_idr: bool,
    ) -> Result<Option<(Vec<u8>, bool)>, String> {
        unsafe {
            if src_w != self.width && self.cached_x_map_src_w != src_w {
                self.x_map = build_x_map(src_w as usize, self.width as usize);
                self.cached_x_map_src_w = src_w;
            }
            let dh = self.height as usize;
            let (dy_start, dy_end) = if self.sw_frame_initialized
                && (self.av.av_frame_is_writable)(self.sw_frame) != 0
                && let Some((sy0, sy1)) = dirty_y
                && sy1 > sy0
                && src_h > 0
            {
                let d0 = ((sy0 as u64 * self.height as u64) / src_h as u64)
                    .saturating_sub(2) as usize;
                let d1 = ((sy1 as u64 * self.height as u64).div_ceil(src_h as u64) + 2)
                    .min(self.height as u64) as usize;
                // Even-align row bounds so 4:2:0 chroma rows split cleanly without artifacts.
                let aligned0 = d0 & !1;
                let aligned1 = ((d1 + 1) & !1).min(dh);
                if aligned1 > aligned0 {
                    (aligned0, aligned1)
                } else {
                    (0, dh)
                }
            } else {
                (0, dh)
            };

            let head = &mut *self.sw_frame.cast::<AvFrameHead>();
            convert_bgra_to_frame(
                src,
                src_w,
                src_h,
                src_stride,
                self.width,
                self.height,
                dy_start,
                dy_end,
                &self.x_map,
                self.sw_fmt,
                head,
            );
            self.sw_frame_initialized = true;
            let submit_frame = if !self.hw_frames_ctx.is_null() {
                (self.av.av_frame_unref)(self.hw_frame);
                if (self.av.av_hwframe_get_buffer)(self.hw_frames_ctx, self.hw_frame, 0) < 0 {
                    return Err("av_hwframe_get_buffer failed".into());
                }
                if (self.av.av_hwframe_transfer_data)(self.hw_frame, self.sw_frame, 0) < 0 {
                    return Err("av_hwframe_transfer_data failed".into());
                }
                self.hw_frame
            } else {
                self.sw_frame
            };

            let pts_ptr = submit_frame
                .cast::<u8>()
                .add(self.av.offsets.frame_pts)
                .cast::<i64>();
            *pts_ptr = self.pts;
            let submit_head = &mut *submit_frame.cast::<AvFrameHead>();
            submit_head.pict_type = if force_idr || self.pts == 0 {
                AV_PICTURE_TYPE_I
            } else {
                AV_PICTURE_TYPE_NONE
            };
            self.pts += 1;

            let send_rc = (self.av.avcodec_send_frame)(self.ctx, submit_frame);
            if send_rc < 0 {
                return Err(format!("avcodec_send_frame failed: {send_rc}"));
            }
            let recv_rc = (self.av.avcodec_receive_packet)(self.ctx, self.pkt);
            if recv_rc == -libc::EAGAIN || recv_rc == AVERROR_EOF {
                return Ok(None);
            }
            if recv_rc < 0 {
                return Err(format!("avcodec_receive_packet failed: {recv_rc}"));
            }
            let phead = &*self.pkt.cast::<AvPacketHead>();
            let out = if !phead.data.is_null() && phead.size > 0 {
                let bytes = std::slice::from_raw_parts(phead.data, phead.size as usize).to_vec();
                let is_key = (phead.flags & AV_PKT_FLAG_KEY) != 0;
                Some((bytes, is_key))
            } else {
                None
            };
            (self.av.av_packet_unref)(self.pkt);
            Ok(out)
        }
    }
}

struct AsyncJob {
    pixels: Vec<u8>,
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dirty_y: Option<(u32, u32)>,
    force_idr: bool,
    meta: EncodedVideoMeta,
}

struct Mailbox {
    pending: Mutex<Option<AsyncJob>>,
    cv: Condvar,
    idle_cv: Condvar,
    stop: AtomicBool,
    in_flight: AtomicUsize,
    pending_bitrate_bps: AtomicU64,
}

/// Pipelined asynchronous in-process Linux hardware encoder (`NVENC` / `VA-API`).
pub struct LavcHwEncoder {
    codec: WireVideoCodec,
    in_width: u32,
    in_height: u32,
    width: u32,
    height: u32,
    mailbox: Option<Arc<Mailbox>>,
    worker: Option<JoinHandle<()>>,
    sync_session: Option<LavcSession>,
}

impl LavcHwEncoder {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        codec: WireVideoCodec,
        in_width: u32,
        in_height: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u64,
        profile: VideoProfile,
        sink: Option<VideoOutputSink>,
    ) -> Result<Self, String> {
        let session = LavcSession::open(codec, width, height, fps, bitrate_bps, profile)?;
        log::info!(
            "in-process hardware encoder opened: {} ({codec:?} {} {in_width}x{in_height}->{width}x{height}@{fps})",
            session.backend_name,
            session.sw_fmt.label()
        );
        if let Some(sink) = sink {
            let mailbox = Arc::new(Mailbox {
                pending: Mutex::new(None),
                cv: Condvar::new(),
                idle_cv: Condvar::new(),
                stop: AtomicBool::new(false),
                in_flight: AtomicUsize::new(0),
                pending_bitrate_bps: AtomicU64::new(0),
            });
            let mb = mailbox.clone();
            let worker = thread::Builder::new()
                .name("crandesk-lavc-enc".into())
                .spawn(move || {
                    let mut sess = session;
                    loop {
                        let job = {
                            let mut guard = mb.pending.lock();
                            while guard.is_none() && !mb.stop.load(Ordering::Acquire) {
                                mb.cv.wait(&mut guard);
                            }
                            if mb.stop.load(Ordering::Acquire) {
                                break;
                            }
                            guard.take()
                        };
                        let Some(job) = job else {
                            continue;
                        };
                        let next_bps = mb.pending_bitrate_bps.swap(0, Ordering::AcqRel);
                        if next_bps > 0 {
                            sess.set_bitrate(next_bps);
                        }
                        let res = sess.encode_bgra(
                            &job.pixels,
                            job.src_w,
                            job.src_h,
                            job.src_stride,
                            job.dirty_y,
                            job.force_idr,
                        );
                        crate::linux::recycle_pixel_buffer(job.pixels);
                        if mb.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
                            mb.idle_cv.notify_all();
                        }
                        match res {
                            Ok(Some((au, is_key))) => {
                                sink(EncodedVideoUnit {
                                    au,
                                    is_key,
                                    is_ltr_refresh: false,
                                    ltr_token: None,
                                    t_encode_ns: now_ns(),
                                    meta: job.meta,
                                });
                            }
                            Ok(None) => {}
                            Err(e) => {
                                log::warn!("in-process lavc encode error: {e}");
                            }
                        }
                    }
                })
                .map_err(|e| format!("spawn lavc worker: {e}"))?;
            Ok(Self {
                codec,
                in_width,
                in_height,
                width,
                height,
                mailbox: Some(mailbox),
                worker: Some(worker),
                sync_session: None,
            })
        } else {
            Ok(Self {
                codec,
                in_width,
                in_height,
                width,
                height,
                mailbox: None,
                worker: None,
                sync_session: Some(session),
            })
        }
    }
}

impl Drop for LavcHwEncoder {
    fn drop(&mut self) {
        if let Some(ref mb) = self.mailbox {
            mb.stop.store(true, Ordering::Release);
            mb.cv.notify_all();
            mb.idle_cv.notify_all();
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl VideoEncoder for LavcHwEncoder {
    fn codec(&self) -> WireVideoCodec {
        self.codec
    }

    fn in_flight(&self) -> usize {
        self.mailbox
            .as_ref()
            .map_or(0, |mb| mb.in_flight.load(Ordering::Acquire))
    }

    fn set_bitrate(&mut self, bitrate_bps: u64) {
        let clamped = bitrate_bps.clamp(1_000_000, 160_000_000);
        if let Some(ref mb) = self.mailbox {
            mb.pending_bitrate_bps.store(clamped, Ordering::Release);
        } else if let Some(ref mut sess) = self.sync_session {
            sess.set_bitrate(clamped);
        }
    }

    fn wait_idle(&self, timeout: std::time::Duration) {
        let Some(ref mb) = self.mailbox else {
            return;
        };
        if mb.in_flight.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut guard = mb.pending.lock();
        if mb.in_flight.load(Ordering::Acquire) > 0 && !mb.stop.load(Ordering::Acquire) {
            let _ = mb.idle_cv.wait_for(&mut guard, timeout);
        }
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_keyframe: bool,
    ) -> Result<Option<(Vec<u8>, bool)>, String> {
        let (tw, th) = frame.stream_size();
        if frame.width != self.in_width
            || frame.height != self.in_height
            || tw != self.width
            || th != self.height
        {
            return Err("frame size changed".into());
        }
        let sess = self
            .sync_session
            .as_mut()
            .ok_or_else(|| "encoder opened in async mode".to_string())?;
        sess.encode_bgra(
            &frame.pixels,
            frame.width,
            frame.height,
            frame.stride,
            None,
            force_keyframe,
        )
    }

    fn submit_async(
        &mut self,
        frame: &mut CapturedFrame,
        recovery: RecoveryRequest,
        meta: EncodedVideoMeta,
        sink: &VideoOutputSink,
    ) -> Result<bool, String> {
        let (tw, th) = frame.stream_size();
        if frame.width != self.in_width
            || frame.height != self.in_height
            || tw != self.width
            || th != self.height
        {
            return Err("frame size changed".into());
        }
        let Some(ref mb) = self.mailbox else {
            let force = !matches!(recovery, RecoveryRequest::None);
            if let Some((au, is_key)) = self.encode(frame, force)? {
                sink(EncodedVideoUnit {
                    au,
                    is_key,
                    is_ltr_refresh: false,
                    ltr_token: None,
                    t_encode_ns: now_ns(),
                    meta,
                });
                return Ok(true);
            }
            return Ok(false);
        };
        let force_idr = !matches!(recovery, RecoveryRequest::None);
        let new_dirty_y = if force_idr {
            None
        } else {
            damage_y_span(frame.damage_rects.as_deref(), frame.height)
        };
        // Zero-copy handoff of the pooled capture buffer to the worker thread (recycled back into
        // `X11Capturer`'s buffer pool immediately after conversion + GPU encode).
        let buf = std::mem::take(&mut frame.pixels);
        let mut guard = mb.pending.lock();
        let (replaced_idr, merged_dirty_y) = match guard.as_ref() {
            Some(old) => {
                let merged = match (old.dirty_y, new_dirty_y) {
                    (Some((a0, a1)), Some((b0, b1))) => Some((a0.min(b0), a1.max(b1))),
                    _ => None,
                };
                (old.force_idr, merged)
            }
            None => (false, new_dirty_y),
        };
        if let Some(old) = guard.replace(AsyncJob {
            pixels: buf,
            src_w: frame.width,
            src_h: frame.height,
            src_stride: frame.stride,
            dirty_y: merged_dirty_y,
            force_idr: force_idr || replaced_idr,
            meta,
        }) {
            crate::linux::recycle_pixel_buffer(old.pixels);
        } else {
            mb.in_flight.fetch_add(1, Ordering::AcqRel);
        }
        mb.cv.notify_one();
        Ok(true)
    }
}

fn damage_y_span(rects: Option<&[(u32, u32, u32, u32)]>, max_h: u32) -> Option<(u32, u32)> {
    let rects = rects?;
    if rects.is_empty() {
        return None;
    }
    let mut y0 = max_h;
    let mut y1 = 0u32;
    for &(_, ry, _, rh) in rects {
        let a = ry.min(max_h);
        let b = ry.saturating_add(rh).min(max_h);
        if b > a {
            y0 = y0.min(a);
            y1 = y1.max(b);
        }
    }
    (y1 > y0).then_some((y0, y1))
}

fn build_x_map(sw: usize, dw: usize) -> Vec<(usize, usize, u32)> {
    (0..dw)
        .map(|dx| {
            let fx = ((dx as u64 * 2 + 1) * sw as u64 * 65536) / (dw as u64 * 2);
            let fx = fx.saturating_sub(32768);
            let x0 = ((fx >> 16) as usize).min(sw.saturating_sub(1));
            let x1 = (x0 + 1).min(sw.saturating_sub(1));
            let wx = ((fx & 0xFFFF) >> 8) as u32;
            (x0 * 4, x1 * 4, wx)
        })
        .collect()
}

/// Full-range BT.709 RGB -> YCbCr (`0..=255` Y, `0..=255` Cb/Cr centered at `128`).
#[inline(always)]
fn bgra_to_ycbcr_bt709_full(b: i32, g: i32, r: i32) -> (u8, u8, u8) {
    let y = ((54 * r + 184 * g + 18 * b + 128) >> 8).clamp(0, 255) as u8;
    let cb = (((-29 * r - 99 * g + 128 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
    let cr = (((128 * r - 116 * g - 12 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
    (y, cb, cr)
}

#[inline(always)]
unsafe fn sample_bilinear_unchecked(
    row0: &[u8],
    row1: &[u8],
    wy: u32,
    o0: usize,
    o1: usize,
    wx: u32,
) -> (i32, i32, i32) {
    let iwx = 256 - wx;
    let iwy = 256 - wy;
    unsafe {
        let b0 = *row0.get_unchecked(o0) as u32 * iwx + *row0.get_unchecked(o1) as u32 * wx;
        let b1 = *row1.get_unchecked(o0) as u32 * iwx + *row1.get_unchecked(o1) as u32 * wx;
        let g0 = *row0.get_unchecked(o0 + 1) as u32 * iwx + *row0.get_unchecked(o1 + 1) as u32 * wx;
        let g1 = *row1.get_unchecked(o0 + 1) as u32 * iwx + *row1.get_unchecked(o1 + 1) as u32 * wx;
        let r0 = *row0.get_unchecked(o0 + 2) as u32 * iwx + *row0.get_unchecked(o1 + 2) as u32 * wx;
        let r1 = *row1.get_unchecked(o0 + 2) as u32 * iwx + *row1.get_unchecked(o1 + 2) as u32 * wx;
        (
            ((b0 * iwy + b1 * wy + 32768) >> 16) as i32,
            ((g0 * iwy + g1 * wy + 32768) >> 16) as i32,
            ((r0 * iwy + r1 * wy + 32768) >> 16) as i32,
        )
    }
}

/// Fast multi-threaded BGRA -> AVFrame YUV conversion over destination rows `dy_start..dy_end`
/// with branchless 1:1 and cached-LUT bilinear downscale paths.
#[allow(clippy::too_many_arguments)]
unsafe fn convert_bgra_to_frame(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_w: u32,
    dst_h: u32,
    dy_start: usize,
    dy_end: usize,
    x_map: &[(usize, usize, u32)],
    fmt: SwInputFormat,
    frame: &mut AvFrameHead,
) {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dy_start = (dy_start & !1).min(dh);
    let dy_end = ((dy_end + 1) & !1).min(dh);
    if dy_end <= dy_start || dw == 0 || sw == 0 || sh == 0 {
        return;
    }
    let same_size = sw == dw && sh == dh;
    let dirty_rows = dy_end - dy_start;
    let threads = thread::available_parallelism()
        .map_or(4, |n| n.get().clamp(1, 16))
        .min((dirty_rows / 32).max(1));

    let src_row_for = |dy: usize| -> (&[u8], &[u8], u32) {
        if same_size {
            let off = dy * src_stride;
            (&src[off..off + sw * 4], &src[off..off + sw * 4], 0)
        } else {
            let fy = ((dy as u64 * 2 + 1) * sh as u64 * 65536) / (dh as u64 * 2);
            let fy = fy.saturating_sub(32768);
            let y0 = ((fy >> 16) as usize).min(sh.saturating_sub(1));
            let y1 = (y0 + 1).min(sh.saturating_sub(1));
            let wy = ((fy & 0xFFFF) >> 8) as u32;
            (
                &src[y0 * src_stride..y0 * src_stride + sw * 4],
                &src[y1 * src_stride..y1 * src_stride + sw * 4],
                wy,
            )
        }
    };

    let pairs_start = dy_start / 2;
    let pairs_count = dirty_rows / 2;
    let pairs_per_thread = pairs_count.div_ceil(threads).max(1);

    match fmt {
        SwInputFormat::Nv12 => {
            let y_stride = frame.linesize[0] as usize;
            let uv_stride = frame.linesize[1] as usize;
            let y_all = unsafe {
                std::slice::from_raw_parts_mut(
                    frame.data[0].add(dy_start * y_stride),
                    dirty_rows * y_stride,
                )
            };
            let uv_all = unsafe {
                std::slice::from_raw_parts_mut(
                    frame.data[1].add(pairs_start * uv_stride),
                    pairs_count * uv_stride,
                )
            };
            thread::scope(|s| {
                let mut y_rem = y_all;
                let mut uv_rem = uv_all;
                for t in 0..threads {
                    let lp0 = t * pairs_per_thread;
                    if lp0 >= pairs_count {
                        break;
                    }
                    let lp1 = ((t + 1) * pairs_per_thread).min(pairs_count);
                    let p_n = lp1 - lp0;
                    let (y_chunk, y_next) = y_rem.split_at_mut(p_n * 2 * y_stride);
                    let (uv_chunk, uv_next) = uv_rem.split_at_mut(p_n * uv_stride);
                    y_rem = y_next;
                    uv_rem = uv_next;
                    let row_ref = &src_row_for;
                    s.spawn(move || {
                        for local_p in 0..p_n {
                            let dy0 = (pairs_start + lp0 + local_p) * 2;
                            let (r0a, r0b, wy0) = row_ref(dy0);
                            let (r1a, r1b, wy1) = row_ref(dy0 + 1);
                            let (y_out0, y_out1) = y_chunk
                                [local_p * 2 * y_stride..(local_p * 2 + 2) * y_stride]
                                .split_at_mut(y_stride);
                            let uv_out = &mut uv_chunk[local_p * uv_stride..];
                            if same_size {
                                for (cx, ((p0, p1), uv_pair)) in r0a
                                    .as_chunks::<8>()
                                    .0
                                    .iter()
                                    .zip(r1a.as_chunks::<8>().0.iter())
                                    .zip(uv_out[..dw].as_chunks_mut::<2>().0.iter_mut())
                                    .enumerate()
                                {
                                    let x0 = cx * 2;
                                    let (y00, cb00, cr00) = bgra_to_ycbcr_bt709_full(
                                        p0[0] as i32,
                                        p0[1] as i32,
                                        p0[2] as i32,
                                    );
                                    let (y01, _, _) = bgra_to_ycbcr_bt709_full(
                                        p0[4] as i32,
                                        p0[5] as i32,
                                        p0[6] as i32,
                                    );
                                    let (y10, cb10, cr10) = bgra_to_ycbcr_bt709_full(
                                        p1[0] as i32,
                                        p1[1] as i32,
                                        p1[2] as i32,
                                    );
                                    let (y11, _, _) = bgra_to_ycbcr_bt709_full(
                                        p1[4] as i32,
                                        p1[5] as i32,
                                        p1[6] as i32,
                                    );
                                    y_out0[x0] = y00;
                                    y_out0[x0 + 1] = y01;
                                    y_out1[x0] = y10;
                                    y_out1[x0 + 1] = y11;
                                    uv_pair[0] = ((cb00 as u16 + cb10 as u16 + 1) >> 1) as u8;
                                    uv_pair[1] = ((cr00 as u16 + cr10 as u16 + 1) >> 1) as u8;
                                }
                            } else {
                                assert!(
                                    r0a.len() >= sw * 4
                                        && r0b.len() >= sw * 4
                                        && r1a.len() >= sw * 4
                                        && r1b.len() >= sw * 4
                                        && x_map.len() >= dw
                                );
                                for cx in 0..(dw / 2) {
                                    let x0 = cx * 2;
                                    let (o0, o1, wx0) = unsafe { *x_map.get_unchecked(x0) };
                                    let (o2, o3, wx1) = unsafe { *x_map.get_unchecked(x0 + 1) };
                                    let (b00, g00, r00) = unsafe {
                                        sample_bilinear_unchecked(r0a, r0b, wy0, o0, o1, wx0)
                                    };
                                    let (b01, g01, r01) = unsafe {
                                        sample_bilinear_unchecked(r0a, r0b, wy0, o2, o3, wx1)
                                    };
                                    let (b10, g10, r10) = unsafe {
                                        sample_bilinear_unchecked(r1a, r1b, wy1, o0, o1, wx0)
                                    };
                                    let (b11, g11, r11) = unsafe {
                                        sample_bilinear_unchecked(r1a, r1b, wy1, o2, o3, wx1)
                                    };
                                    let (y00, cb00, cr00) = bgra_to_ycbcr_bt709_full(b00, g00, r00);
                                    let (y01, _, _) = bgra_to_ycbcr_bt709_full(b01, g01, r01);
                                    let (y10, cb10, cr10) = bgra_to_ycbcr_bt709_full(b10, g10, r10);
                                    let (y11, _, _) = bgra_to_ycbcr_bt709_full(b11, g11, r11);
                                    y_out0[x0] = y00;
                                    y_out0[x0 + 1] = y01;
                                    y_out1[x0] = y10;
                                    y_out1[x0 + 1] = y11;
                                    uv_out[cx * 2] = ((cb00 as u16 + cb10 as u16 + 1) >> 1) as u8;
                                    uv_out[cx * 2 + 1] =
                                        ((cr00 as u16 + cr10 as u16 + 1) >> 1) as u8;
                                }
                            }
                        }
                    });
                }
            });
        }
        SwInputFormat::P010Le => {
            let y_stride = frame.linesize[0] as usize;
            let uv_stride = frame.linesize[1] as usize;
            let y_all = unsafe {
                std::slice::from_raw_parts_mut(
                    frame.data[0].add(dy_start * y_stride),
                    dirty_rows * y_stride,
                )
            };
            let uv_all = unsafe {
                std::slice::from_raw_parts_mut(
                    frame.data[1].add(pairs_start * uv_stride),
                    pairs_count * uv_stride,
                )
            };
            thread::scope(|s| {
                let mut y_rem = y_all;
                let mut uv_rem = uv_all;
                for t in 0..threads {
                    let lp0 = t * pairs_per_thread;
                    if lp0 >= pairs_count {
                        break;
                    }
                    let lp1 = ((t + 1) * pairs_per_thread).min(pairs_count);
                    let p_n = lp1 - lp0;
                    let (y_chunk, y_next) = y_rem.split_at_mut(p_n * 2 * y_stride);
                    let (uv_chunk, uv_next) = uv_rem.split_at_mut(p_n * uv_stride);
                    y_rem = y_next;
                    uv_rem = uv_next;
                    let row_ref = &src_row_for;
                    s.spawn(move || {
                        let put16 = |dst: &mut [u8], idx: usize, v: u16| {
                            let b = v.to_le_bytes();
                            dst[idx * 2] = b[0];
                            dst[idx * 2 + 1] = b[1];
                        };
                        for local_p in 0..p_n {
                            let dy0 = (pairs_start + lp0 + local_p) * 2;
                            let (r0a, r0b, wy0) = row_ref(dy0);
                            let (r1a, r1b, wy1) = row_ref(dy0 + 1);
                            let (y_out0, y_out1) = y_chunk
                                [local_p * 2 * y_stride..(local_p * 2 + 2) * y_stride]
                                .split_at_mut(y_stride);
                            let uv_out = &mut uv_chunk[local_p * uv_stride..];
                            if same_size {
                                for (cx, (p0, p1)) in r0a
                                    .as_chunks::<8>()
                                    .0
                                    .iter()
                                    .zip(r1a.as_chunks::<8>().0.iter())
                                    .enumerate()
                                {
                                    let x0 = cx * 2;
                                    let (y00, cb00, cr00) = bgra_to_ycbcr_bt709_full(
                                        p0[0] as i32,
                                        p0[1] as i32,
                                        p0[2] as i32,
                                    );
                                    let (y01, _, _) = bgra_to_ycbcr_bt709_full(
                                        p0[4] as i32,
                                        p0[5] as i32,
                                        p0[6] as i32,
                                    );
                                    let (y10, cb10, cr10) = bgra_to_ycbcr_bt709_full(
                                        p1[0] as i32,
                                        p1[1] as i32,
                                        p1[2] as i32,
                                    );
                                    let (y11, _, _) = bgra_to_ycbcr_bt709_full(
                                        p1[4] as i32,
                                        p1[5] as i32,
                                        p1[6] as i32,
                                    );
                                    put16(y_out0, x0, (y00 as u16) << 8);
                                    put16(y_out0, x0 + 1, (y01 as u16) << 8);
                                    put16(y_out1, x0, (y10 as u16) << 8);
                                    put16(y_out1, x0 + 1, (y11 as u16) << 8);
                                    put16(uv_out, cx * 2, ((cb00 as u16 + cb10 as u16) << 7) & 0xFFC0);
                                    put16(uv_out, cx * 2 + 1, ((cr00 as u16 + cr10 as u16) << 7) & 0xFFC0);
                                }
                            } else {
                                assert!(
                                    r0a.len() >= sw * 4
                                        && r0b.len() >= sw * 4
                                        && r1a.len() >= sw * 4
                                        && r1b.len() >= sw * 4
                                        && x_map.len() >= dw
                                );
                                for cx in 0..(dw / 2) {
                                    let x0 = cx * 2;
                                    let (o0, o1, wx0) = unsafe { *x_map.get_unchecked(x0) };
                                    let (o2, o3, wx1) = unsafe { *x_map.get_unchecked(x0 + 1) };
                                    let (b00, g00, r00) = unsafe {
                                        sample_bilinear_unchecked(r0a, r0b, wy0, o0, o1, wx0)
                                    };
                                    let (b01, g01, r01) = unsafe {
                                        sample_bilinear_unchecked(r0a, r0b, wy0, o2, o3, wx1)
                                    };
                                    let (b10, g10, r10) = unsafe {
                                        sample_bilinear_unchecked(r1a, r1b, wy1, o0, o1, wx0)
                                    };
                                    let (b11, g11, r11) = unsafe {
                                        sample_bilinear_unchecked(r1a, r1b, wy1, o2, o3, wx1)
                                    };
                                    let (y00, cb00, cr00) = bgra_to_ycbcr_bt709_full(b00, g00, r00);
                                    let (y01, _, _) = bgra_to_ycbcr_bt709_full(b01, g01, r01);
                                    let (y10, cb10, cr10) = bgra_to_ycbcr_bt709_full(b10, g10, r10);
                                    let (y11, _, _) = bgra_to_ycbcr_bt709_full(b11, g11, r11);
                                    put16(y_out0, x0, (y00 as u16) << 8);
                                    put16(y_out0, x0 + 1, (y01 as u16) << 8);
                                    put16(y_out1, x0, (y10 as u16) << 8);
                                    put16(y_out1, x0 + 1, (y11 as u16) << 8);
                                    put16(uv_out, cx * 2, ((cb00 as u16 + cb10 as u16) << 7) & 0xFFC0);
                                    put16(uv_out, cx * 2 + 1, ((cr00 as u16 + cr10 as u16) << 7) & 0xFFC0);
                                }
                            }
                        }
                    });
                }
            });
        }
        SwInputFormat::Yuv444P => {
            let y_stride = frame.linesize[0] as usize;
            let u_stride = frame.linesize[1] as usize;
            let v_stride = frame.linesize[2] as usize;
            let y_all = unsafe {
                std::slice::from_raw_parts_mut(
                    frame.data[0].add(dy_start * y_stride),
                    dirty_rows * y_stride,
                )
            };
            let u_all = unsafe {
                std::slice::from_raw_parts_mut(
                    frame.data[1].add(dy_start * u_stride),
                    dirty_rows * u_stride,
                )
            };
            let v_all = unsafe {
                std::slice::from_raw_parts_mut(
                    frame.data[2].add(dy_start * v_stride),
                    dirty_rows * v_stride,
                )
            };
            let rows_per_thread = dirty_rows.div_ceil(threads).max(1);
            thread::scope(|s| {
                let mut y_rem = y_all;
                let mut u_rem = u_all;
                let mut v_rem = v_all;
                for t in 0..threads {
                    let ly0 = t * rows_per_thread;
                    if ly0 >= dirty_rows {
                        break;
                    }
                    let ly1 = ((t + 1) * rows_per_thread).min(dirty_rows);
                    let rows = ly1 - ly0;
                    let (y_chunk, y_next) = y_rem.split_at_mut(rows * y_stride);
                    let (u_chunk, u_next) = u_rem.split_at_mut(rows * u_stride);
                    let (v_chunk, v_next) = v_rem.split_at_mut(rows * v_stride);
                    y_rem = y_next;
                    u_rem = u_next;
                    v_rem = v_next;
                    let row_ref = &src_row_for;
                    s.spawn(move || {
                        for local_y in 0..rows {
                            let (ra, rb, wy) = row_ref(dy_start + ly0 + local_y);
                            let yo = &mut y_chunk[local_y * y_stride..local_y * y_stride + dw];
                            let uo = &mut u_chunk[local_y * u_stride..local_y * u_stride + dw];
                            let vo = &mut v_chunk[local_y * v_stride..local_y * v_stride + dw];
                            if same_size {
                                for ((px, y_dst), (u_dst, v_dst)) in ra
                                    .as_chunks::<4>()
                                    .0
                                    .iter()
                                    .zip(yo.iter_mut())
                                    .zip(uo.iter_mut().zip(vo.iter_mut()))
                                {
                                    let (y, cb, cr) = bgra_to_ycbcr_bt709_full(
                                        px[0] as i32,
                                        px[1] as i32,
                                        px[2] as i32,
                                    );
                                    *y_dst = y;
                                    *u_dst = cb;
                                    *v_dst = cr;
                                }
                            } else {
                                assert!(ra.len() >= sw * 4 && rb.len() >= sw * 4 && x_map.len() >= dw);
                                for (((&(o0, o1, wx), y_dst), u_dst), v_dst) in x_map[..dw]
                                    .iter()
                                    .zip(yo.iter_mut())
                                    .zip(uo.iter_mut())
                                    .zip(vo.iter_mut())
                                {
                                    let (b, g, r) = unsafe {
                                        sample_bilinear_unchecked(ra, rb, wy, o0, o1, wx)
                                    };
                                    let (y, cb, cr) = bgra_to_ycbcr_bt709_full(b, g, r);
                                    *y_dst = y;
                                    *u_dst = cb;
                                    *v_dst = cr;
                                }
                            }
                        }
                    });
                }
            });
        }
        SwInputFormat::Vuyx => {
            let stride = frame.linesize[0] as usize;
            let all = unsafe {
                std::slice::from_raw_parts_mut(
                    frame.data[0].add(dy_start * stride),
                    dirty_rows * stride,
                )
            };
            let rows_per_thread = dirty_rows.div_ceil(threads).max(1);
            thread::scope(|s| {
                let mut rem = all;
                for t in 0..threads {
                    let ly0 = t * rows_per_thread;
                    if ly0 >= dirty_rows {
                        break;
                    }
                    let ly1 = ((t + 1) * rows_per_thread).min(dirty_rows);
                    let rows = ly1 - ly0;
                    let (chunk, next) = rem.split_at_mut(rows * stride);
                    rem = next;
                    let row_ref = &src_row_for;
                    s.spawn(move || {
                        for local_y in 0..rows {
                            let (ra, rb, wy) = row_ref(dy_start + ly0 + local_y);
                            let dst = &mut chunk[local_y * stride..local_y * stride + dw * 4];
                            if same_size {
                                for (px, out) in ra
                                    .as_chunks::<4>()
                                    .0
                                    .iter()
                                    .zip(dst.as_chunks_mut::<4>().0.iter_mut())
                                {
                                    let (y, cb, cr) = bgra_to_ycbcr_bt709_full(
                                        px[0] as i32,
                                        px[1] as i32,
                                        px[2] as i32,
                                    );
                                    out[0] = cr;
                                    out[1] = cb;
                                    out[2] = y;
                                    out[3] = 255;
                                }
                            } else {
                                assert!(ra.len() >= sw * 4 && rb.len() >= sw * 4 && x_map.len() >= dw);
                                for (&(o0, o1, wx), out) in
                                    x_map[..dw].iter().zip(dst.as_chunks_mut::<4>().0.iter_mut())
                                {
                                    let (b, g, r) = unsafe {
                                        sample_bilinear_unchecked(ra, rb, wy, o0, o1, wx)
                                    };
                                    let (y, cb, cr) = bgra_to_ycbcr_bt709_full(b, g, r);
                                    out[0] = cr;
                                    out[1] = cb;
                                    out[2] = y;
                                    out[3] = 255;
                                }
                            }
                        }
                    });
                }
            });
        }
    }
}
