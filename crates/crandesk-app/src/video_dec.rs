//! Real-time hardware video decoder wrapping Cranpose's `VideoDecoder` (`DecodeOrder::LowLatency`).
//!
//! Uses VideoToolbox on macOS/iOS, VA-API DMABUF on Linux, and MediaCodec on Android.

use crandesk_proto::message::WireVideoCodec;
use cranpose_services::{
    AccessUnit, DecodeOrder, DecodedFrames, DecoderConfig, DecoderOutput, VideoCodec, VideoDecoder,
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
                return Ok(None);
            }
            let vc = match codec {
                WireVideoCodec::H264 => VideoCodec::H264,
                WireVideoCodec::Hevc => VideoCodec::Hevc,
            };
            let cfg = DecoderConfig::new(
                vc,
                width.max(16),
                height.max(16),
                DecoderOutput::Frames { depth: 4 },
            )
            .with_order(DecodeOrder::LowLatency);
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
}
