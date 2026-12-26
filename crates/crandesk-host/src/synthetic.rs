//! Deterministic synthetic display/input/cursor backend for headless CI and stage-by-stage
//! latency benchmarking without requiring OS screen-recording permissions.

use crate::{CapturedFrame, CursorBitmapData, CursorCapturer, InputInjector, ScreenCapturer};
use crandesk_proto::message::{DisplayInfo, InputAction};
use crandesk_proto::now_ns;
use crandesk_proto::wire::CursorPos;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct SharedCursor {
    pub prev_x: i32,
    pub prev_y: i32,
    pub x: i32,
    pub y: i32,
    pub seq: u32,
    pub dirty: bool,
    pub sent_bitmap: bool,
    pub flash_frames: u32,
}

pub struct SyntheticCapturer {
    width: u32,
    height: u32,
    fps: u32,
    frame_no: u64,
    last_tick: Instant,
    pixels: Vec<u8>,
    cursor: Arc<Mutex<SharedCursor>>,
    region_tag: u8,
    reconfig_needs_idr: bool,
}

impl SyntheticCapturer {
    pub fn new(width: u32, height: u32, fps: u32) -> Self {
        let pixels = vec![0u8; (width * height * 4) as usize];
        Self {
            width,
            height,
            fps: fps.max(1),
            frame_no: 0,
            last_tick: Instant::now() - Duration::from_secs(1),
            pixels,
            cursor: Arc::new(Mutex::new(SharedCursor {
                x: (width / 2) as i32,
                y: (height / 2) as i32,
                dirty: true,
                ..Default::default()
            })),
            region_tag: 1,
            reconfig_needs_idr: false,
        }
    }

    pub fn shared_cursor(&self) -> Arc<Mutex<SharedCursor>> {
        self.cursor.clone()
    }
}

impl ScreenCapturer for SyntheticCapturer {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            index: 0,
            name: format!("Synthetic {}x{}@{}", self.width, self.height, self.fps),
            width: self.width,
            height: self.height,
            refresh_hz: self.fps,
            scale_milli: 1000,
            primary: true,
        }]
    }

    fn select_display(&mut self, _index: u8) -> Result<(), String> {
        Ok(())
    }

    fn set_region_tagged(&mut self, _x: f32, _y: f32, _w: f32, _h: f32, tag: u8) {
        self.region_tag = tag;
        self.reconfig_needs_idr = true;
    }

    fn capture(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, String> {
        let interval = Duration::from_secs_f64(1.0 / self.fps as f64);
        let elapsed = self.last_tick.elapsed();
        if elapsed < interval {
            let wait = (interval - elapsed).min(timeout);
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
            if self.last_tick.elapsed() < interval {
                return Ok(None);
            }
        }
        self.last_tick = Instant::now();
        self.frame_no += 1;

        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        // Static dark backdrop for frame 1, then only update a crisp moving marker & cursor echo
        // so tile mode behaves just like a real desktop (small localized edits!).
        if self.frame_no == 1 {
            for y in 0..h {
                for x in 0..w {
                    let off = y * stride + x * 4;
                    let grid = ((x % 128 == 0) || (y % 128 == 0)) as u8;
                    self.pixels[off] = 28 + grid * 18;
                    self.pixels[off + 1] = 22 + grid * 14;
                    self.pixels[off + 2] = 18 + grid * 12;
                    self.pixels[off + 3] = 255;
                }
            }
        }

        // Clear and redraw a small 32x32 moving pulse box + cursor target box.
        let prev_x = (((self.frame_no.saturating_sub(1)) * 4) as usize) % w.saturating_sub(32).max(1);
        let cur_x = ((self.frame_no * 4) as usize) % w.saturating_sub(32).max(1);
        for &(bx, color) in &[(prev_x, [18u8, 22, 28, 255]), (cur_x, [70u8, 200, 120, 255])] {
            for dy in 0..32.min(h) {
                let y = 20 + dy;
                if y >= h {
                    break;
                }
                for dx in 0..32 {
                    let x = bx + dx;
                    if x >= w {
                        break;
                    }
                    let off = y * stride + x * 4;
                    self.pixels[off..off + 4].copy_from_slice(&color);
                }
            }
        }

        let (prev_cx, prev_cy, cx, cy, flash) = {
            let mut c = self.cursor.lock();
            let f = c.flash_frames > 0;
            if f {
                c.flash_frames -= 1;
            }
            let px = c.prev_x.clamp(0, (w as i32) - 1) as usize;
            let py = c.prev_y.clamp(0, (h as i32) - 1) as usize;
            let nx = c.x.clamp(0, (w as i32) - 1) as usize;
            let ny = c.y.clamp(0, (h as i32) - 1) as usize;
            c.prev_x = c.x;
            c.prev_y = c.y;
            (px, py, nx, ny, f)
        };
        for dy in 0..12 {
            let y = (prev_cy + dy).min(h - 1);
            for dx in 0..12 {
                let x = (prev_cx + dx).min(w - 1);
                let off = y * stride + x * 4;
                self.pixels[off..off + 4].copy_from_slice(&[18u8, 22, 28, 255]);
            }
        }
        let rect_col = if flash {
            [40u8, 120, 255, 255]
        } else {
            [240u8, 180, 70, 255]
        };
        // Draw tiny 12x12 marker echoing injected pointer position for end-to-end latency probes.
        for dy in 0..12 {
            let y = (cy + dy).min(h - 1);
            for dx in 0..12 {
                let x = (cx + dx).min(w - 1);
                let off = y * stride + x * 4;
                self.pixels[off..off + 4].copy_from_slice(&rect_col);
            }
        }

        let damage_rects = if self.frame_no == 1 {
            None
        } else {
            Some(vec![
                (prev_x as u32, 20, 32, 32),
                (cur_x as u32, 20, 32, 32),
                (prev_cx as u32, prev_cy as u32, 12, 12),
                (cx as u32, cy as u32, 12, 12),
            ])
        };

        Ok(Some(CapturedFrame {
            width: self.width,
            height: self.height,
            target_width: self.width,
            target_height: self.height,
            stride,
            is_bgra: true,
            pixels: self.pixels.clone(),
            #[cfg(target_os = "macos")]
            native_pb: None,
            pre_encoded: None,
            damage_rects,
            cursor_baked: false,
            t_capture_ns: now_ns(),
            region_tag: self.region_tag,
            force_idr: std::mem::take(&mut self.reconfig_needs_idr),
        }))
    }
}

pub struct SyntheticInput {
    cursor: Arc<Mutex<SharedCursor>>,
}

impl SyntheticInput {
    pub fn new(cursor: Arc<Mutex<SharedCursor>>) -> Self {
        Self { cursor }
    }
}

impl InputInjector for SyntheticInput {
    fn inject(&mut self, action: &InputAction, display: &DisplayInfo) {
        let mut c = self.cursor.lock();
        match action {
            InputAction::PointerMoveAbs { x, y } => {
                c.x = (*x * display.width as f32).round() as i32;
                c.y = (*y * display.height as f32).round() as i32;
                c.seq = c.seq.wrapping_add(1);
                c.dirty = true;
            }
            InputAction::PointerMoveRel { dx, dy } => {
                c.x = (c.x + dx).clamp(0, display.width as i32 - 1);
                c.y = (c.y + dy).clamp(0, display.height as i32 - 1);
                c.seq = c.seq.wrapping_add(1);
                c.dirty = true;
            }
            InputAction::PointerButton { pressed: true, .. }
            | InputAction::PointerDragStart { .. } => {
                c.flash_frames = 8;
            }
            _ => {}
        }
    }
}

pub struct SyntheticCursor {
    cursor: Arc<Mutex<SharedCursor>>,
}

impl SyntheticCursor {
    pub fn new(cursor: Arc<Mutex<SharedCursor>>) -> Self {
        Self { cursor }
    }
}

impl CursorCapturer for SyntheticCursor {
    fn poll(&mut self, _display: &DisplayInfo) -> Option<(CursorPos, Option<CursorBitmapData>)> {
        let mut c = self.cursor.lock();
        if !c.dirty {
            return None;
        }
        c.dirty = false;
        let bitmap = if !c.sent_bitmap {
            c.sent_bitmap = true;
            let mut rgba = vec![0u8; 16 * 16 * 4];
            for i in 0..14usize {
                for j in 0..=i.min(10) {
                    let off = (i * 16 + j) * 4;
                    let edge = j == 0 || j == i.min(10) || i == 13;
                    rgba[off..off + 4].copy_from_slice(if edge {
                        &[20, 20, 20, 255]
                    } else {
                        &[255, 255, 255, 255]
                    });
                }
            }
            Some(CursorBitmapData {
                id: 1,
                width: 16,
                height: 16,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba,
            })
        } else {
            None
        };
        Some((
            CursorPos {
                seq: c.seq,
                visible: true,
                t_host_ns: now_ns(),
                cursor_id: 1,
                x: c.x,
                y: c.y,
            },
            bitmap,
        ))
    }
}
