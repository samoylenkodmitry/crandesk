//! Real-time hardware video decoder wrapping Cranpose's `VideoDecoder` (`DecodeOrder::LowLatency`).
//!
//! Uses VideoToolbox on macOS/iOS, VA-API DMABUF on Linux, and MediaCodec on Android.

use crandesk_proto::message::WireVideoCodec;
use cranpose_services::{
    AccessUnit, ColorPrimaries, ColorRange, ColorTransfer, DecodeOrder, DecodedFrames,
    DecoderConfig, DecoderOutput, DecoderStats, VideoCodec, VideoColorInfo, VideoDecoder,
};
use std::time::Duration;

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
}
