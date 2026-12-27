//! Fast dirty-tile diffing and LZ4 compression for sub-millisecond crisp desktop streaming.
//!
//! Splits the display into a grid of square tiles (default 64×64 = 16 KB BGRA).
//! Only tiles whose pixels changed since the last encoded frame are compressed and sent.
//! When LZ4 does not shrink a tile by at least ~8%, raw pixels are sent directly to save CPU.

use crandesk_proto::message::TileEncoding;
use crandesk_proto::wire::{TILE_HEADER_LEN, TileHeader, tile_flags};
use std::collections::HashMap;

/// Default tile edge length in pixels (64×64×4 = 16 KB uncompressed).
pub const DEFAULT_TILE_SIZE: u16 = 64;

/// A single dirty tile ready to be fragmented and sent over UDP.
#[derive(Clone, Debug)]
pub struct DirtyTile {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub encoding: TileEncoding,
    pub payload: Vec<u8>,
}

/// CPU pixel buffer in packed 32-bit BGRA8 or RGBA8 layout.
#[derive(Clone, Debug)]
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    pub is_bgra: bool,
    pub pixels: Vec<u8>,
}

impl FrameBuffer {
    pub fn new(width: u32, height: u32, is_bgra: bool) -> Self {
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|p| p.checked_mul(4))
            .expect("framebuffer size overflow");
        Self {
            width,
            height,
            is_bgra,
            pixels: vec![0u8; len],
        }
    }

    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }

    /// Converts in-place or into `out` as tightly packed RGBA8 for renderers that expect RGBA.
    pub fn copy_to_rgba(&self, out: &mut Vec<u8>) {
        out.resize(self.pixels.len(), 0);
        if !self.is_bgra {
            out.copy_from_slice(&self.pixels);
            return;
        }
        for (src, dst) in self
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
        {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }
    }
}

/// Compares frames against a cached previous copy and emits LZ4/raw dirty tiles.
pub struct TileEncoder {
    tile_size: u16,
    width: u32,
    height: u32,
    prev: Vec<u8>,
    has_prev: bool,
    tile_scratch: Vec<u8>,
    comp_scratch: Vec<u8>,
}

impl TileEncoder {
    pub fn new(tile_size: u16) -> Self {
        Self {
            tile_size: tile_size.max(16),
            width: 0,
            height: 0,
            prev: Vec::new(),
            has_prev: false,
            tile_scratch: Vec::new(),
            comp_scratch: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.has_prev = false;
    }

    /// Encodes all changed tiles from `pixels` (tightly packed or with `stride` bytes per row).
    /// When `damage_rects` is provided (e.g. from XDamage), only those rectangles are scanned.
    /// Returns `(tiles, changed_fraction)`.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        width: u32,
        height: u32,
        stride: usize,
        is_bgra: bool,
        pixels: &[u8],
        force_keyframe: bool,
        damage_rects: Option<&[(u32, u32, u32, u32)]>,
    ) -> (Vec<DirtyTile>, f32) {
        let packed_stride = width as usize * 4;
        let expected_len = packed_stride * height as usize;
        if width == 0 || height == 0 || stride < packed_stride || pixels.len() < stride * (height as usize - 1) + packed_stride {
            return (Vec::new(), 0.0);
        }

        let resized = self.width != width || self.height != height || self.prev.len() != expected_len;
        if resized {
            self.width = width;
            self.height = height;
            self.prev.resize(expected_len, 0);
            self.has_prev = false;
        }
        let full = force_keyframe || !self.has_prev;
        let ts = self.tile_size as u32;
        let cols = width.div_ceil(ts);
        let rows = height.div_ceil(ts);
        let total_tiles = (cols * rows) as f32;

        let mut dirty = Vec::new();
        let mut changed_tiles = 0u32;

        // Build per-tile dirty mask if explicit damage rects are given and not full keyframe.
        let tile_mask = if !full {
            damage_rects.map(|rects| {
                let mut mask = vec![false; (cols * rows) as usize];
                for &(rx, ry, rw, rh) in rects {
                    if rw == 0 || rh == 0 {
                        continue;
                    }
                    let x0 = rx.min(width) / ts;
                    let y0 = ry.min(height) / ts;
                    let x1 = rx.saturating_add(rw).min(width).div_ceil(ts);
                    let y1 = ry.saturating_add(rh).min(height).div_ceil(ts);
                    for ty in y0..y1 {
                        for tx in x0..x1 {
                            mask[(ty * cols + tx) as usize] = true;
                        }
                    }
                }
                mask
            })
        } else {
            None
        };

        for ty in 0..rows {
            let py = ty * ts;
            let th = (height - py).min(ts);
            for tx in 0..cols {
                if let Some(ref mask) = tile_mask
                    && !mask[(ty * cols + tx) as usize]
                {
                    continue;
                }
                let px = tx * ts;
                let tw = (width - px).min(ts);
                let row_bytes = tw as usize * 4;

                let mut changed = full;
                if !changed {
                    for row in 0..th {
                        let y = (py + row) as usize;
                        let src_off = y * stride + px as usize * 4;
                        let dst_off = y * packed_stride + px as usize * 4;
                        if pixels[src_off..src_off + row_bytes]
                            != self.prev[dst_off..dst_off + row_bytes]
                        {
                            changed = true;
                            break;
                        }
                    }
                }
                if !changed {
                    continue;
                }

                changed_tiles += 1;
                let tile_len = row_bytes * th as usize;
                self.tile_scratch.resize(tile_len, 0);
                for row in 0..th {
                    let y = (py + row) as usize;
                    let src_off = y * stride + px as usize * 4;
                    let prev_off = y * packed_stride + px as usize * 4;
                    let scratch_off = row as usize * row_bytes;
                    let src = &pixels[src_off..src_off + row_bytes];
                    self.prev[prev_off..prev_off + row_bytes].copy_from_slice(src);
                    self.tile_scratch[scratch_off..scratch_off + row_bytes].copy_from_slice(src);
                }

                // Compress with LZ4 block; fall back to raw when incompressible.
                // Ensure `comp_scratch` has capacity once without zero-filling 16 KB per tile.
                let max_comp = lz4_flex::block::get_maximum_output_size(tile_len);
                if self.comp_scratch.len() < max_comp {
                    self.comp_scratch.resize(max_comp, 0);
                }
                let (encoding, payload) = match lz4_flex::block::compress_into(
                    &self.tile_scratch,
                    &mut self.comp_scratch[..max_comp],
                ) {
                    Ok(n) if n + 32 < tile_len * 15 / 16 => {
                        let enc = if is_bgra {
                            TileEncoding::Lz4Bgra
                        } else {
                            TileEncoding::Lz4Rgba
                        };
                        (enc, self.comp_scratch[..n].to_vec())
                    }
                    _ => {
                        let enc = if is_bgra {
                            TileEncoding::RawBgra
                        } else {
                            TileEncoding::RawRgba
                        };
                        (enc, self.tile_scratch.clone())
                    }
                };

                dirty.push(DirtyTile {
                    x: px as u16,
                    y: py as u16,
                    w: tw as u16,
                    h: th as u16,
                    encoding,
                    payload,
                });
            }
        }

        self.has_prev = true;
        let fraction = if total_tiles > 0.0 {
            changed_tiles as f32 / total_tiles
        } else {
            0.0
        };
        (dirty, fraction)
    }
}

/// Splits a batch of `DirtyTile`s into MTU-safe plaintext UDP datagram payloads.
#[allow(clippy::too_many_arguments)]
pub fn packetize_tiles(
    frame_seq: u32,
    frame_w: u16,
    frame_h: u16,
    tiles: &[DirtyTile],
    keyframe: bool,
    cursor_baked: bool,
    ack_input_seq: u32,
    t_capture_ns: u64,
    t_encode_ns: u64,
    max_udp_payload: usize,
) -> Vec<Vec<u8>> {
    let max_chunk = max_udp_payload.saturating_sub(TILE_HEADER_LEN).max(64);
    let mut packets = Vec::new();
    let total = tiles.len();
    for (idx, tile) in tiles.iter().enumerate() {
        let is_last_tile = idx + 1 == total;
        let total_len = tile.payload.len();
        let mut offset = 0usize;
        while offset < total_len || (total_len == 0 && offset == 0) {
            let end = (offset + max_chunk).min(total_len);
            let is_last_frag = end == total_len;
            let mut flags = 0u8;
            if keyframe {
                flags |= tile_flags::KEYFRAME;
            }
            if cursor_baked {
                flags |= tile_flags::CURSOR_BAKED;
            }
            if is_last_tile && is_last_frag {
                flags |= tile_flags::FRAME_END;
            }
            let hdr = TileHeader {
                flags,
                encoding: tile.encoding,
                frame_seq,
                frame_w,
                frame_h,
                x: tile.x,
                y: tile.y,
                w: tile.w,
                h: tile.h,
                total_len: total_len as u32,
                frag_offset: offset as u32,
                ack_input_seq,
                t_capture_ns,
                t_encode_ns,
            };
            let mut pkt = vec![0u8; TILE_HEADER_LEN + (end - offset)];
            let hdr_slice: &mut [u8; TILE_HEADER_LEN] =
                (&mut pkt[..TILE_HEADER_LEN]).try_into().expect("header len");
            hdr.encode(hdr_slice);
            pkt[TILE_HEADER_LEN..].copy_from_slice(&tile.payload[offset..end]);
            packets.push(pkt);
            if total_len == 0 {
                break;
            }
            offset = end;
        }
    }
    packets
}

/// Errors produced when reassembling or decoding incoming tiles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TileReassemblyError {
    MalformedHeader,
    OutOfBounds,
    Decompress,
    SizeMismatch,
}

struct PartialTile {
    data: Vec<u8>,
    received: usize,
    seen_ranges: Vec<(usize, usize)>,
}

/// Reassembles fragmented tile UDP datagrams into complete compressed tiles.
/// Tiles are applied immediately as each finishes — never stalled waiting for an entire frame!
pub struct TilePacketAssembler {
    partials: HashMap<(u32, u16, u16), PartialTile>,
    max_frame_seq: u32,
}

impl Default for TilePacketAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl TilePacketAssembler {
    pub fn new() -> Self {
        Self {
            partials: HashMap::new(),
            max_frame_seq: 0,
        }
    }

    /// Feeds one plaintext `KIND_TILE` datagram.
    /// Returns `Ok(Some((header, full_payload)))` when a tile completes.
    pub fn push(&mut self, pkt: &[u8]) -> Result<Option<(TileHeader, Vec<u8>)>, TileReassemblyError> {
        let hdr = TileHeader::decode(pkt).ok_or(TileReassemblyError::MalformedHeader)?;
        let frag = &pkt[TILE_HEADER_LEN..];
        let total = hdr.total_len as usize;
        let offset = hdr.frag_offset as usize;
        if offset.checked_add(frag.len()).is_none_or(|end| end > total) || total > 4 * 1024 * 1024 {
            return Err(TileReassemblyError::OutOfBounds);
        }
        // Fast path: unfragmented tile (common for LZ4 UI/text updates).
        if offset == 0 && frag.len() == total {
            self.advance_seq(hdr.frame_seq);
            return Ok(Some((hdr, frag.to_vec())));
        }

        self.advance_seq(hdr.frame_seq);
        let key = (hdr.frame_seq, hdr.x, hdr.y);
        let entry = self.partials.entry(key).or_insert_with(|| PartialTile {
            data: vec![0u8; total],
            received: 0,
            seen_ranges: Vec::new(),
        });
        if entry.data.len() != total {
            self.partials.remove(&key);
            return Err(TileReassemblyError::SizeMismatch);
        }
        let end = offset + frag.len();
        if !entry.seen_ranges.iter().any(|&(s, e)| s <= offset && end <= e) {
            entry.data[offset..end].copy_from_slice(frag);
            entry.seen_ranges.push((offset, end));
            entry.received += frag.len();
        }
        if entry.received >= total {
            let done = self.partials.remove(&key).expect("present");
            return Ok(Some((hdr, done.data)));
        }
        Ok(None)
    }

    fn advance_seq(&mut self, frame_seq: u32) {
        if frame_seq > self.max_frame_seq {
            self.max_frame_seq = frame_seq;
            // Prune tiles older than 8 frames to keep memory bounded under loss.
            let min_keep = frame_seq.saturating_sub(8);
            self.partials.retain(|&(seq, _, _), _| seq >= min_keep);
        }
    }
}

/// Decodes a completed tile straight into an RGBA8 framebuffer (swizzling BGRA->RGBA inline).
pub struct TileDecoder {
    scratch: Vec<u8>,
}

impl Default for TileDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl TileDecoder {
    pub fn new() -> Self {
        Self {
            scratch: Vec::new(),
        }
    }

    /// Applies `payload` at `(hdr.x, hdr.y)` directly into an RGBA8 buffer (swizzling BGRA->RGBA
    /// in place with zero per-tile heap allocation).
    pub fn decode_into_rgba(
        &mut self,
        hdr: &TileHeader,
        payload: &[u8],
        dst_rgba: &mut FrameBuffer,
    ) -> Result<(), TileReassemblyError> {
        let fw = hdr.frame_w as u32;
        let fh = hdr.frame_h as u32;
        if dst_rgba.width != fw || dst_rgba.height != fh || dst_rgba.is_bgra {
            *dst_rgba = FrameBuffer::new(fw, fh, false);
        }
        let tw = hdr.w as usize;
        let th = hdr.h as usize;
        let expected = tw * th * 4;
        if (hdr.x as u32 + hdr.w as u32) > fw || (hdr.y as u32 + hdr.h as u32) > fh {
            return Err(TileReassemblyError::OutOfBounds);
        }
        let raw = if hdr.encoding.is_lz4() {
            self.scratch.resize(expected, 0);
            let n = lz4_flex::block::decompress_into(payload, &mut self.scratch)
                .map_err(|_| TileReassemblyError::Decompress)?;
            if n != expected {
                return Err(TileReassemblyError::SizeMismatch);
            }
            &self.scratch[..expected]
        } else {
            if payload.len() != expected {
                return Err(TileReassemblyError::SizeMismatch);
            }
            payload
        };

        let dst_stride = dst_rgba.stride();
        let row_bytes = tw * 4;
        let is_bgra = hdr.encoding.is_bgra();
        for row in 0..th {
            let dy = hdr.y as usize + row;
            let dst_off = dy * dst_stride + hdr.x as usize * 4;
            let src_off = row * row_bytes;
            let src_row = &raw[src_off..src_off + row_bytes];
            let dst_row = &mut dst_rgba.pixels[dst_off..dst_off + row_bytes];
            if is_bgra {
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            } else {
                dst_row.copy_from_slice(src_row);
                for d in dst_row.as_chunks_mut::<4>().0 {
                    d[3] = 255;
                }
            }
        }
        Ok(())
    }
}
