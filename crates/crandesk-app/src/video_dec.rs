//! Real-time hardware video decoder wrapping Cranpose's `VideoDecoder` (`DecodeOrder::LowLatency`).
//!
//! Uses VideoToolbox on macOS/iOS, VA-API DMABUF on Linux, and MediaCodec on Android.

use crandesk_proto::caps;
use crandesk_proto::message::WireVideoCodec;
use cranpose_services::{
    AccessUnit, ColorPrimaries, ColorRange, ColorTransfer, DecodeOrder, DecodedFrames,
    DecoderConfig, DecoderOutput, DecoderStats, VideoCodec, VideoColorInfo, VideoDecoder,
};
use std::sync::OnceLock;
use std::time::Duration;

/// Probes local hardware decoder capabilities once and returns the matching `caps::HEVC_*` flags
/// to advertise in `ClientHello` so hosts stream 4:4:4 or 10-bit HEVC whenever supported in HW.
pub fn detect_client_video_caps() -> u32 {
    static CACHED: OnceLock<u32> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let mut flags = 0u32;
        if let Ok(hevc_caps) = VideoDecoder::capabilities(VideoCodec::Hevc)
            && hevc_caps.hdr_10bit == Some(true)
            && hevc_caps.hardware_accelerated != Some(false)
        {
            flags |= caps::HEVC_10BIT;
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        if probe_apple_hevc_444_hw_decode() {
            flags |= caps::HEVC_444;
        }
        log::info!(
            "client video decoder caps: 10bit={}, 444={}",
            (flags & caps::HEVC_10BIT) != 0,
            (flags & caps::HEVC_444) != 0,
        );
        flags
    })
}

/// Runs a sub-millisecond VideoToolbox probe verifying that this Apple device can create a
/// hardware-accelerated `VTDecompressionSession` for HEVC Main444 (`444f` bi-planar IOSurface).
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn probe_apple_hevc_444_hw_decode() -> bool {
    use std::ffi::c_void;
    use std::ptr;

    // Minimal valid 64x64 HEVC Main444 VPS, SPS, and PPS parameter sets.
    const VPS: [u8; 23] = [
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0xbe, 0x08, 0x00,
        0x00, 0x03, 0x00, 0x00, 0x1e, 0x17, 0x02, 0x40,
    ];
    const SPS: [u8; 40] = [
        0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0xbe, 0x08, 0x00, 0x00, 0x03, 0x00,
        0x00, 0x1e, 0x90, 0x02, 0x84, 0x08, 0x38, 0x18, 0x7c, 0x40, 0xbd, 0xc8, 0xb2, 0x29, 0x7f,
        0xe5, 0xcf, 0xe2, 0x7f, 0x53, 0x70, 0x20, 0x20, 0x20, 0x08,
    ];
    const PPS: [u8; 7] = [0x44, 0x01, 0xc0, 0x72, 0xf0, 0x53, 0x24];
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;
    const K_444F: i32 = 0x3434_3466; // '444f'

    #[repr(C)]
    struct CfCallbacks {
        _priv: [u8; 0],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFAllocatorDefault: *const c_void;
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: CfCallbacks;
        static kCFTypeDictionaryValueCallBacks: CfCallbacks;
        fn CFDictionaryCreate(
            alloc: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            count: isize,
            kcb: *const CfCallbacks,
            vcb: *const CfCallbacks,
        ) -> *const c_void;
        fn CFNumberCreate(alloc: *const c_void, kind: isize, val: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }
    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        static kCVPixelBufferPixelFormatTypeKey: *const c_void;
        static kCVPixelBufferIOSurfacePropertiesKey: *const c_void;
        static kCVPixelBufferMetalCompatibilityKey: *const c_void;
    }
    #[link(name = "CoreMedia", kind = "framework")]
    unsafe extern "C" {
        fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            alloc: *const c_void,
            count: usize,
            ptrs: *const *const u8,
            sizes: *const usize,
            nal_len: i32,
            ext: *const c_void,
            out: *mut *const c_void,
        ) -> i32;
    }
    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        #[cfg(target_os = "macos")]
        static kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: *const c_void;
        fn VTDecompressionSessionCreate(
            alloc: *const c_void,
            fmt: *const c_void,
            spec: *const c_void,
            attrs: *const c_void,
            cb: *const c_void,
            out: *mut *mut c_void,
        ) -> i32;
        fn VTDecompressionSessionInvalidate(sess: *mut c_void);
    }

    unsafe {
        let ptrs = [VPS.as_ptr(), SPS.as_ptr(), PPS.as_ptr()];
        let sizes = [VPS.len(), SPS.len(), PPS.len()];
        let mut fmt: *const c_void = ptr::null();
        let st = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            kCFAllocatorDefault,
            3,
            ptrs.as_ptr(),
            sizes.as_ptr(),
            4,
            ptr::null(),
            &mut fmt,
        );
        if st != 0 || fmt.is_null() {
            return false;
        }
        let fmt_num = CFNumberCreate(
            kCFAllocatorDefault,
            K_CF_NUMBER_SINT32_TYPE,
            &K_444F as *const i32 as *const c_void,
        );
        let empty = CFDictionaryCreate(
            kCFAllocatorDefault,
            ptr::null(),
            ptr::null(),
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        let attr_keys = [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferIOSurfacePropertiesKey,
            kCVPixelBufferMetalCompatibilityKey,
        ];
        let attr_vals = [fmt_num, empty, kCFBooleanTrue];
        let attrs = CFDictionaryCreate(
            kCFAllocatorDefault,
            attr_keys.as_ptr(),
            attr_vals.as_ptr(),
            3,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        #[cfg(target_os = "macos")]
        let spec = {
            let k = [kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder];
            let v = [kCFBooleanTrue];
            CFDictionaryCreate(
                kCFAllocatorDefault,
                k.as_ptr(),
                v.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        };
        #[cfg(not(target_os = "macos"))]
        let spec: *const c_void = ptr::null();

        let mut sess: *mut c_void = ptr::null_mut();
        let dst = VTDecompressionSessionCreate(
            kCFAllocatorDefault,
            fmt,
            spec,
            attrs,
            ptr::null(),
            &mut sess,
        );
        let ok = dst == 0 && !sess.is_null();
        if !sess.is_null() {
            VTDecompressionSessionInvalidate(sess);
            CFRelease(sess as *const c_void);
        }
        if !spec.is_null() {
            CFRelease(spec);
        }
        CFRelease(attrs);
        CFRelease(empty);
        CFRelease(fmt_num);
        CFRelease(fmt);
        ok
    }
}

/// Stateful low-latency Annex-B decoder that lazily opens or reconfigures on codec/size changes.
pub struct LowLatencyDecoder {
    decoder: Option<VideoDecoder>,
    frames: Option<DecodedFrames>,
    active: Option<(WireVideoCodec, u32, u32)>,
    pts_us: u64,
}

impl Default for LowLatencyDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl LowLatencyDecoder {
    pub fn new() -> Self {
        Self {
            decoder: None,
            frames: None,
            active: None,
            pts_us: 0,
        }
    }

    /// Submits one complete Annex-B H.264/HEVC access unit.
    /// Returns the shared `DecodedFrames` queue when newly created or reconfigured.
    pub fn submit(
        &mut self,
        codec: WireVideoCodec,
        width: u32,
        height: u32,
        is_keyframe: bool,
        annex_b: &[u8],
        metadata: u64,
    ) -> Result<Option<DecodedFrames>, String> {
        let mut new_frames = None;
        if self.active != Some((codec, width, height)) {
            if !is_keyframe {
                return Err(format!(
                    "stream format/size change to {codec:?} {width}x{height} requires keyframe"
                ));
            }
            // Release the existing hardware decoder BEFORE opening the new one.
            // Mobile OMX hardware VPUs (e.g. Qualcomm Snapdragon 4K HEVC) reject a second
            // concurrent instance with NO_MEMORY / CodecErrorInsufficientResource if the old
            // session is still allocated when configure() runs.
            self.decoder = None;
            self.frames = None;
            self.active = None;
            let vc = match codec {
                WireVideoCodec::H264 => VideoCodec::H264,
                WireVideoCodec::Hevc => VideoCodec::Hevc,
            };
            // Depth 3 keeps minimum glass-to-glass queue latency while giving hardware decoders
            // (including Android OMX/MediaCodec) enough buffers to overlap decode and display.
            let mut cfg = DecoderConfig::new(
                vc,
                width.max(16),
                height.max(16),
                DecoderOutput::Frames { depth: 3 },
            )
            .with_order(DecodeOrder::LowLatency)
            .with_color(VideoColorInfo {
                primaries: ColorPrimaries::Bt709,
                range: ColorRange::Full,
                transfer: ColorTransfer::Sdr,
            });
            // Cover first-IDR output-port allocation on mobile OMX decoders without tripping Full.
            cfg.input_wait = Duration::from_millis(60);
            let dec = VideoDecoder::new(cfg).map_err(|e| format!("VideoDecoder init: {e:?}"))?;
            let frames = dec.frames();
            new_frames = Some(frames.clone());
            self.decoder = Some(dec);
            self.frames = Some(frames);
            self.active = Some((codec, width, height));
        }

        if let Some(ref mut dec) = self.decoder {
            self.pts_us = self.pts_us.saturating_add(4_166);
            dec.submit(AccessUnit {
                data: annex_b,
                timestamp: Duration::from_micros(self.pts_us),
                metadata,
            })
            .map_err(|e| format!("VideoDecoder submit: {e:?}"))?;
        }
        Ok(new_frames)
    }

    pub fn frames(&self) -> Option<DecodedFrames> {
        self.frames.clone()
    }

    /// Snapshot of real hardware decode timings and drop counters from Cranpose's decoder.
    pub fn stats(&self) -> Option<DecoderStats> {
        self.frames.as_ref().map(DecodedFrames::stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submit_rejects_non_keyframe_on_format_or_size_change() {
        let mut dec = LowLatencyDecoder::new();
        match dec.submit(WireVideoCodec::Hevc, 1920, 1080, false, &[0, 0, 0, 1, 2], 1) {
            Err(err) => assert!(err.contains("requires keyframe"), "unexpected err: {err}"),
            Ok(_) => panic!("non-keyframe on uninitialized/resized decoder must signal recovery"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_detects_hevc_10bit_and_444_hardware_caps() {
        let c = detect_client_video_caps();
        assert_ne!(c & caps::HEVC_10BIT, 0, "macOS should report HEVC 10-bit HW decode");
        assert_ne!(c & caps::HEVC_444, 0, "Apple Silicon should report HEVC 4:4:4 HW decode");
    }
}
