//! Linux X11 ultra-low-latency host backend:
//! - XShm shared-memory capture (zero socket copy)
//! - XDamage incremental dirty rectangles (near-zero idle CPU)
//! - XFixes cursor position + bitmap hotspot capture (cached by hash)
//! - XTest direct pointer/keyboard injection
//!
//! Uses direct FFI against system `libX11`, `libXext`, `libXdamage`, `libXfixes`, and `libXtst`.

#![allow(non_camel_case_types, non_upper_case_globals)]

use crate::{CapturedFrame, CursorBitmapData, CursorCapturer, InputInjector, ScreenCapturer};
use crandesk_proto::message::{DisplayInfo, InputAction, Key, MouseButton, mods};
use crandesk_proto::now_ns;
use crandesk_proto::wire::CursorPos;
use parking_lot::Mutex;
use std::ffi::{c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use std::ptr;
use std::sync::OnceLock;
use std::time::Duration;

fn pixel_pool() -> &'static Mutex<Vec<Vec<u8>>> {
    static POOL: OnceLock<Mutex<Vec<Vec<u8>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::with_capacity(4)))
}

/// Borrows a pre-allocated pixel buffer of exact length `len` from the Linux frame pool,
/// avoiding per-frame 50 MB `mmap`/`munmap` page-fault and TLB-shootdown stalls on X11 hosts.
pub(crate) fn take_pixel_buffer(len: usize) -> Vec<u8> {
    let mut pool = pixel_pool().lock();
    if let Some(pos) = pool.iter().position(|v| v.capacity() >= len) {
        let mut buf = pool.swap_remove(pos);
        buf.resize(len, 0);
        return buf;
    }
    vec![0u8; len]
}

/// Returns a finished frame buffer to the Linux frame pool (capped at 4 reusable buffers).
pub(crate) fn recycle_pixel_buffer(buf: Vec<u8>) {
    if buf.capacity() == 0 {
        return;
    }
    let mut pool = pixel_pool().lock();
    if pool.len() < 4 {
        pool.push(buf);
    }
}

type Display = c_void;
type Window = c_ulong;
type Drawable = c_ulong;
type Damage = c_ulong;
type Atom = c_ulong;
type KeySym = c_ulong;
type KeyCode = c_uchar;
type Bool = c_int;
type Status = c_int;

const ZPixmap: c_int = 2;
const IPC_PRIVATE: c_int = 0;
const IPC_CREAT: c_int = 0o1000;
const IPC_RMID: c_int = 0;
const XDamageReportDeltaRectangles: c_int = 1;
const XFixesDisplayCursorNotifyMask: c_ulong = 1;

#[repr(C)]
struct XShmSegmentInfo {
    shmseg: c_ulong,
    shmid: c_int,
    shmaddr: *mut c_char,
    read_only: Bool,
}

#[repr(C)]
struct XImage {
    width: c_int,
    height: c_int,
    xoffset: c_int,
    format: c_int,
    data: *mut c_char,
    byte_order: c_int,
    bitmap_unit: c_int,
    bitmap_bit_order: c_int,
    bitmap_pad: c_int,
    depth: c_int,
    bytes_per_line: c_int,
    bits_per_pixel: c_int,
    red_mask: c_ulong,
    green_mask: c_ulong,
    blue_mask: c_ulong,
    obdata: *mut c_void,
}

#[repr(C)]
struct XRectangle {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

#[repr(C)]
struct XFixesCursorImage {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    xhot: u16,
    yhot: u16,
    cursor_serial: c_ulong,
    pixels: *mut c_ulong,
    atom: Atom,
    name: *const c_char,
}

#[link(name = "X11")]
unsafe extern "C" {
    fn XOpenDisplay(name: *const c_char) -> *mut Display;
    fn XCloseDisplay(dpy: *mut Display) -> c_int;
    fn XDefaultScreen(dpy: *mut Display) -> c_int;
    fn XRootWindow(dpy: *mut Display, screen: c_int) -> Window;
    fn XDisplayWidth(dpy: *mut Display, screen: c_int) -> c_int;
    fn XDisplayHeight(dpy: *mut Display, screen: c_int) -> c_int;
    fn XDefaultVisual(dpy: *mut Display, screen: c_int) -> *mut c_void;
    fn XDefaultDepth(dpy: *mut Display, screen: c_int) -> c_int;
    fn XFlush(dpy: *mut Display) -> c_int;
    fn XSync(dpy: *mut Display, discard: Bool) -> c_int;
    fn XConnectionNumber(dpy: *mut Display) -> c_int;
    fn XPending(dpy: *mut Display) -> c_int;
    fn XNextEvent(dpy: *mut Display, event: *mut [u64; 24]) -> c_int;
    fn XDestroyImage(image: *mut XImage) -> c_int;
    fn XKeysymToKeycode(dpy: *mut Display, keysym: KeySym) -> KeyCode;
    fn XkbKeycodeToKeysym(dpy: *mut Display, kc: KeyCode, group: c_int, level: c_int) -> KeySym;
    fn XQueryPointer(
        dpy: *mut Display,
        w: Window,
        root_return: *mut Window,
        child_return: *mut Window,
        root_x: *mut c_int,
        root_y: *mut c_int,
        win_x: *mut c_int,
        win_y: *mut c_int,
        mask_return: *mut c_uint,
    ) -> Bool;
    fn XInitThreads() -> Status;
}

#[link(name = "Xext")]
unsafe extern "C" {
    fn XShmQueryExtension(dpy: *mut Display) -> Bool;
    fn XShmCreateImage(
        dpy: *mut Display,
        visual: *mut c_void,
        depth: c_uint,
        format: c_int,
        data: *mut c_char,
        shminfo: *mut XShmSegmentInfo,
        width: c_uint,
        height: c_uint,
    ) -> *mut XImage;
    fn XShmAttach(dpy: *mut Display, shminfo: *mut XShmSegmentInfo) -> Bool;
    fn XShmDetach(dpy: *mut Display, shminfo: *mut XShmSegmentInfo) -> Bool;
    fn XShmGetImage(
        dpy: *mut Display,
        d: Drawable,
        image: *mut XImage,
        x: c_int,
        y: c_int,
        plane_mask: c_ulong,
    ) -> Bool;
}

#[link(name = "Xdamage")]
unsafe extern "C" {
    fn XDamageQueryExtension(
        dpy: *mut Display,
        event_base: *mut c_int,
        error_base: *mut c_int,
    ) -> Bool;
    fn XDamageCreate(dpy: *mut Display, drawable: Drawable, level: c_int) -> Damage;
    fn XDamageDestroy(dpy: *mut Display, damage: Damage);
    fn XDamageSubtract(dpy: *mut Display, damage: Damage, repair: c_ulong, parts: c_ulong);
}

#[link(name = "Xfixes")]
unsafe extern "C" {
    fn XFixesQueryExtension(
        dpy: *mut Display,
        event_base: *mut c_int,
        error_base: *mut c_int,
    ) -> Bool;
    fn XFixesCreateRegion(
        dpy: *mut Display,
        rectangles: *mut XRectangle,
        nrectangles: c_int,
    ) -> c_ulong;
    fn XFixesDestroyRegion(dpy: *mut Display, region: c_ulong);
    fn XFixesFetchRegion(
        dpy: *mut Display,
        region: c_ulong,
        nrectangles: *mut c_int,
    ) -> *mut XRectangle;
    fn XFixesGetCursorImage(dpy: *mut Display) -> *mut XFixesCursorImage;
    fn XFree(data: *mut c_void) -> c_int;
    fn XFixesSelectCursorInput(dpy: *mut Display, win: Window, mask: c_ulong);
}

#[link(name = "Xtst")]
unsafe extern "C" {
    fn XTestFakeMotionEvent(
        dpy: *mut Display,
        screen: c_int,
        x: c_int,
        y: c_int,
        delay: c_ulong,
    ) -> c_int;
    fn XTestFakeRelativeMotionEvent(
        dpy: *mut Display,
        dx: c_int,
        dy: c_int,
        delay: c_ulong,
    ) -> c_int;
    fn XTestFakeButtonEvent(
        dpy: *mut Display,
        button: c_uint,
        is_press: Bool,
        delay: c_ulong,
    ) -> c_int;
    fn XTestFakeKeyEvent(
        dpy: *mut Display,
        keycode: c_uint,
        is_press: Bool,
        delay: c_ulong,
    ) -> c_int;
}

unsafe extern "C" {
    fn shmget(key: c_int, size: usize, shmflg: c_int) -> c_int;
    fn shmat(shmid: c_int, shmaddr: *const c_void, shmflg: c_int) -> *mut c_void;
    fn shmdt(shmaddr: *const c_void) -> c_int;
    fn shmctl(shmid: c_int, cmd: c_int, buf: *mut c_void) -> c_int;
}

fn ensure_xinit_threads() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| unsafe {
        XInitThreads();
    });
}

fn open_display() -> Result<*mut Display, String> {
    ensure_xinit_threads();
    let dpy = unsafe { XOpenDisplay(ptr::null()) };
    if dpy.is_null() {
        return Err("XOpenDisplay failed (check DISPLAY)".into());
    }
    Ok(dpy)
}

pub struct X11Capturer {
    dpy: *mut Display,
    screen: c_int,
    root: Window,
    width: u32,
    height: u32,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
    stream_w: u32,
    stream_h: u32,
    client_viewport_px: Option<(u32, u32)>,
    image: *mut XImage,
    shm: Box<XShmSegmentInfo>,
    shadow: Vec<u8>,
    shadow_valid: bool,
    damage: Damage,
    has_damage: bool,
    first_frame: bool,
    region_tag: u8,
    reconfig_needs_idr: bool,
}

// SAFETY: XInitThreads is called before opening the Display and each struct owns its own Display*.
unsafe impl Send for X11Capturer {}

impl X11Capturer {
    unsafe fn create_shm_image(
        dpy: *mut Display,
        screen: c_int,
        width: u32,
        height: u32,
    ) -> Result<(*mut XImage, Box<XShmSegmentInfo>), String> {
        let visual = unsafe { XDefaultVisual(dpy, screen) };
        let depth = unsafe { XDefaultDepth(dpy, screen) } as c_uint;
        let mut shm = Box::new(XShmSegmentInfo {
            shmseg: 0,
            shmid: -1,
            shmaddr: ptr::null_mut(),
            read_only: 0,
        });
        let image = unsafe {
            XShmCreateImage(
                dpy,
                visual,
                depth,
                ZPixmap,
                ptr::null_mut(),
                shm.as_mut(),
                width,
                height,
            )
        };
        if image.is_null() {
            return Err("XShmCreateImage failed".into());
        }
        let size = unsafe { ((*image).bytes_per_line as usize) * ((*image).height as usize) };
        shm.shmid = unsafe { shmget(IPC_PRIVATE, size, IPC_CREAT | 0o600) };
        if shm.shmid < 0 {
            unsafe { XDestroyImage(image) };
            return Err("shmget failed".into());
        }
        let addr = unsafe { shmat(shm.shmid, ptr::null(), 0) };
        if addr as c_long == -1 {
            unsafe {
                shmctl(shm.shmid, IPC_RMID, ptr::null_mut());
                XDestroyImage(image);
            }
            return Err("shmat failed".into());
        }
        shm.shmaddr = addr as *mut c_char;
        unsafe { (*image).data = shm.shmaddr };
        if unsafe { XShmAttach(dpy, shm.as_mut()) } == 0 {
            unsafe {
                shmdt(shm.shmaddr as *const c_void);
                shmctl(shm.shmid, IPC_RMID, ptr::null_mut());
                XDestroyImage(image);
            }
            return Err("XShmAttach failed".into());
        }
        unsafe { XSync(dpy, 0) };
        Ok((image, shm))
    }

    unsafe fn destroy_shm_image(dpy: *mut Display, image: *mut XImage, shm: &mut XShmSegmentInfo) {
        unsafe {
            XShmDetach(dpy, shm);
            XSync(dpy, 0);
            XDestroyImage(image);
            shmdt(shm.shmaddr as *const c_void);
            shmctl(shm.shmid, IPC_RMID, ptr::null_mut());
        }
    }

    pub fn new(_display_index: u8) -> Result<Self, String> {
        let dpy = open_display()?;
        unsafe {
            if XShmQueryExtension(dpy) == 0 {
                XCloseDisplay(dpy);
                return Err("XShm extension unavailable".into());
            }
            let screen = XDefaultScreen(dpy);
            let root = XRootWindow(dpy, screen);
            let width = (XDisplayWidth(dpy, screen) as u32) & !1;
            let height = (XDisplayHeight(dpy, screen) as u32) & !1;

            let (image, shm) = match Self::create_shm_image(dpy, screen, width, height) {
                Ok(v) => v,
                Err(e) => {
                    XCloseDisplay(dpy);
                    return Err(e);
                }
            };

            let mut ev = 0;
            let mut er = 0;
            let has_damage = XDamageQueryExtension(dpy, &mut ev, &mut er) != 0
                && XFixesQueryExtension(dpy, &mut ev, &mut er) != 0;
            let damage = if has_damage {
                XDamageCreate(dpy, root, XDamageReportDeltaRectangles)
            } else {
                0
            };

            let (stream_w, stream_h) = crate::compute_linux_stream_size(width, height, None);
            Ok(Self {
                dpy,
                screen,
                root,
                width,
                height,
                crop_x: 0,
                crop_y: 0,
                crop_w: width,
                crop_h: height,
                stream_w,
                stream_h,
                client_viewport_px: None,
                image,
                shm,
                shadow: Vec::new(),
                shadow_valid: false,
                damage,
                has_damage,
                first_frame: true,
                region_tag: 1,
                reconfig_needs_idr: false,
            })
        }
    }

    fn drain_damage(&self) -> Option<Vec<(u32, u32, u32, u32)>> {
        if !self.has_damage || self.damage == 0 {
            return None;
        }
        unsafe {
            let region = XFixesCreateRegion(self.dpy, ptr::null_mut(), 0);
            XDamageSubtract(self.dpy, self.damage, 0, region);
            let mut nrects: c_int = 0;
            let ptr = XFixesFetchRegion(self.dpy, region, &mut nrects);
            let mut rects = Vec::new();
            if !ptr.is_null() && nrects > 0 {
                let slice = std::slice::from_raw_parts(ptr, nrects as usize);
                let cx0 = self.crop_x;
                let cy0 = self.crop_y;
                let cx1 = cx0 + self.crop_w;
                let cy1 = cy0 + self.crop_h;
                for r in slice {
                    let rx0 = r.x.max(0) as u32;
                    let ry0 = r.y.max(0) as u32;
                    let rx1 = rx0.saturating_add(r.width as u32).min(self.width);
                    let ry1 = ry0.saturating_add(r.height as u32).min(self.height);
                    let ix0 = rx0.max(cx0);
                    let iy0 = ry0.max(cy0);
                    let ix1 = rx1.min(cx1);
                    let iy1 = ry1.min(cy1);
                    if ix1 > ix0 && iy1 > iy0 {
                        rects.push((ix0 - cx0, iy0 - cy0, ix1 - ix0, iy1 - iy0));
                    }
                }
                XFree(ptr as *mut c_void);
            }
            XFixesDestroyRegion(self.dpy, region);
            Some(rects)
        }
    }
}

impl Drop for X11Capturer {
    fn drop(&mut self) {
        unsafe {
            if self.damage != 0 {
                XDamageDestroy(self.dpy, self.damage);
            }
            Self::destroy_shm_image(self.dpy, self.image, self.shm.as_mut());
            XCloseDisplay(self.dpy);
        }
    }
}

impl ScreenCapturer for X11Capturer {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            index: self.screen as u8,
            name: format!("X11 {}x{}", self.width, self.height),
            width: self.width,
            height: self.height,
            refresh_hz: 144,
            scale_milli: 1000,
            primary: true,
        }]
    }

    fn select_display(&mut self, _index: u8) -> Result<(), String> {
        Ok(())
    }

    fn set_region(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.set_region_tagged(x, y, w, h, self.region_tag);
    }

    fn set_region_tagged(&mut self, x: f32, y: f32, w: f32, h: f32, tag: u8) {
        let (rx, ry, rw, rh) = crandesk_proto::message::sanitize_region(x, y, w, h);
        if tag != 0 {
            self.region_tag = tag;
        }
        let full = rx <= 0.001 && ry <= 0.001 && rw >= 0.999 && rh >= 0.999;
        let (nw, nh) = if full {
            (self.width, self.height)
        } else {
            let raw_w = ((rw * self.width as f32).round() as u32).clamp(160, self.width);
            let raw_h = ((rh * self.height as f32).round() as u32).clamp(120, self.height);
            // Quantize zoomed crop dims to multiples of 16 so panning doesn't re-init VA-API.
            let qw = (((raw_w + 8) & !15).clamp(160, self.width)) & !1;
            let qh = (((raw_h + 8) & !15).clamp(120, self.height)) & !1;
            (qw, qh)
        };
        let nx = ((rx * self.width as f32).round() as u32).min(self.width.saturating_sub(nw));
        let ny = ((ry * self.height as f32).round() as u32).min(self.height.saturating_sub(nh));
        if nx == self.crop_x && ny == self.crop_y && nw == self.crop_w && nh == self.crop_h {
            self.first_frame = true;
            self.reconfig_needs_idr = true;
            return;
        }
        if nw != self.crop_w || nh != self.crop_h {
            unsafe {
                if let Ok((new_img, new_shm)) =
                    Self::create_shm_image(self.dpy, self.screen, nw, nh)
                {
                    Self::destroy_shm_image(self.dpy, self.image, self.shm.as_mut());
                    self.image = new_img;
                    self.shm = new_shm;
                    self.crop_w = nw;
                    self.crop_h = nh;
                }
            }
        }
        self.crop_x = nx;
        self.crop_y = ny;
        self.shadow_valid = false;
        let (sw, sh) =
            crate::compute_linux_stream_size(self.crop_w, self.crop_h, self.client_viewport_px);
        self.stream_w = sw;
        self.stream_h = sh;
        self.first_frame = true;
        self.reconfig_needs_idr = true;
    }

    fn set_client_viewport(&mut self, width_px: u32, height_px: u32) {
        let next = (width_px >= 180 && height_px >= 180).then_some((width_px, height_px));
        if self.client_viewport_px == next {
            return;
        }
        self.client_viewport_px = next;
        let (sw, sh) =
            crate::compute_linux_stream_size(self.crop_w, self.crop_h, self.client_viewport_px);
        if (sw, sh) != (self.stream_w, self.stream_h) {
            log::info!(
                "X11Capturer viewport {}x{} -> crop={}x{} stream={}x{}",
                width_px,
                height_px,
                self.crop_w,
                self.crop_h,
                sw,
                sh
            );
            self.stream_w = sw;
            self.stream_h = sh;
            self.first_frame = true;
            self.reconfig_needs_idr = true;
        }
    }

    fn current_stream_size(&self) -> Option<(u32, u32)> {
        Some((self.stream_w, self.stream_h))
    }

    fn request_static_capture(&mut self) {
        self.first_frame = true;
        self.reconfig_needs_idr = true;
    }

    fn capture(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, String> {
        let damage_rects = if self.first_frame {
            self.first_frame = false;
            None
        } else if self.has_damage {
            let mut rects = self.drain_damage();
            if rects.as_ref().is_some_and(|r| r.is_empty()) {
                // Block on the X11 socket up to `timeout` instead of busy-spinning at 100% CPU
                // while the desktop is static, waking immediately on any XDamageNotify event.
                unsafe {
                    let mut pfd = libc::pollfd {
                        fd: XConnectionNumber(self.dpy),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let ms = timeout.as_millis().clamp(1, 50) as c_int;
                    let ready = libc::poll(&mut pfd, 1, ms);
                    if ready <= 0 {
                        return Ok(None);
                    }
                    let mut ev = [0u64; 24];
                    while XPending(self.dpy) > 0 {
                        XNextEvent(self.dpy, &mut ev);
                    }
                }
                rects = self.drain_damage();
                if rects.as_ref().is_some_and(|r| r.is_empty()) {
                    return Ok(None);
                }
            }
            rects
        } else {
            None
        };

        let t_capture_ns = now_ns();
        unsafe {
            let full_stride = (*self.image).bytes_per_line as usize;
            let len = full_stride * self.crop_h as usize;
            let bpp = (*self.image).bits_per_pixel;
            let partial_bbox = if self.shadow_valid
                && bpp == 32
                && full_stride == self.crop_w as usize * 4
                && self.shadow.len() == len
                && let Some(ref rects) = damage_rects
                && !rects.is_empty()
            {
                let mut bx0 = self.crop_w;
                let mut by0 = self.crop_h;
                let mut bx1 = 0u32;
                let mut by1 = 0u32;
                for &(rx, ry, rw, rh) in rects {
                    let x0 = rx.min(self.crop_w);
                    let y0 = ry.min(self.crop_h);
                    let x1 = rx.saturating_add(rw).min(self.crop_w);
                    let y1 = ry.saturating_add(rh).min(self.crop_h);
                    if x1 > x0 && y1 > y0 {
                        bx0 = bx0.min(x0);
                        by0 = by0.min(y0);
                        bx1 = bx1.max(x1);
                        by1 = by1.max(y1);
                    }
                }
                if bx1 > bx0 && by1 > by0 {
                    let bw = bx1 - bx0;
                    let bh = by1 - by0;
                    let crop_area = self.crop_w as u64 * self.crop_h as u64;
                    if (bw as u64 * bh as u64) * 10 <= crop_area * 7 {
                        Some((bx0, by0, bw, bh))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            if let Some((bx, by, bw, bh)) = partial_bbox {
                // Capture only the dirty bounding box over XShm (up to 55x faster than reading
                // back a full 5760x2160 multi-monitor root framebuffer over PCIe).
                let sub_stride = bw as usize * 4;
                (*self.image).width = bw as c_int;
                (*self.image).height = bh as c_int;
                (*self.image).bytes_per_line = sub_stride as c_int;
                let ok = XShmGetImage(
                    self.dpy,
                    self.root,
                    self.image,
                    (self.crop_x + bx) as c_int,
                    (self.crop_y + by) as c_int,
                    !0,
                );
                (*self.image).width = self.crop_w as c_int;
                (*self.image).height = self.crop_h as c_int;
                (*self.image).bytes_per_line = full_stride as c_int;
                if ok == 0 {
                    return Err("XShmGetImage (partial) failed".into());
                }
                let src = std::slice::from_raw_parts((*self.image).data as *const u8, sub_stride * bh as usize);
                let bx_off = bx as usize * 4;
                for row in 0..bh as usize {
                    let dst_off = (by as usize + row) * full_stride + bx_off;
                    let src_off = row * sub_stride;
                    self.shadow[dst_off..dst_off + sub_stride]
                        .copy_from_slice(&src[src_off..src_off + sub_stride]);
                }
            } else {
                if XShmGetImage(
                    self.dpy,
                    self.root,
                    self.image,
                    self.crop_x as c_int,
                    self.crop_y as c_int,
                    !0,
                ) == 0
                {
                    return Err("XShmGetImage failed".into());
                }
                if self.shadow.len() != len {
                    self.shadow.resize(len, 0);
                }
                self.shadow
                    .copy_from_slice(std::slice::from_raw_parts((*self.image).data as *const u8, len));
                self.shadow_valid = true;
            }

            let mut pixels = take_pixel_buffer(len);
            pixels.copy_from_slice(&self.shadow);
            Ok(Some(CapturedFrame {
                width: self.crop_w,
                height: self.crop_h,
                target_width: self.stream_w,
                target_height: self.stream_h,
                stride: full_stride,
                is_bgra: true,
                pixels,
                pre_encoded: None,
                damage_rects,
                cursor_baked: false,
                t_capture_ns,
                region_tag: self.region_tag,
                force_idr: std::mem::take(&mut self.reconfig_needs_idr),
            }))
        }
    }
}

pub struct X11Input {
    dpy: *mut Display,
    screen: c_int,
}

unsafe impl Send for X11Input {}

impl X11Input {
    pub fn new() -> Result<Self, String> {
        let dpy = open_display()?;
        let screen = unsafe { XDefaultScreen(dpy) };
        Ok(Self { dpy, screen })
    }

    fn press_keysym(&self, sym: KeySym, pressed: bool) {
        unsafe {
            let kc = XKeysymToKeycode(self.dpy, sym);
            if kc != 0 {
                XTestFakeKeyEvent(self.dpy, kc as c_uint, Bool::from(pressed), 0);
            }
        }
    }
}

impl Drop for X11Input {
    fn drop(&mut self) {
        unsafe {
            XCloseDisplay(self.dpy);
        }
    }
}

impl InputInjector for X11Input {
    fn inject(&mut self, action: &InputAction, display: &DisplayInfo) {
        unsafe {
            match action {
                InputAction::PointerMoveAbs { x, y } => {
                    let px = (*x * display.width as f32).round() as c_int;
                    let py = (*y * display.height as f32).round() as c_int;
                    XTestFakeMotionEvent(self.dpy, self.screen, px, py, 0);
                }
                InputAction::PointerMoveRel { dx, dy } => {
                    XTestFakeRelativeMotionEvent(self.dpy, *dx, *dy, 0);
                }
                InputAction::PointerButton {
                    button, pressed, x, y,
                } => {
                    let px = (*x * display.width as f32).round() as c_int;
                    let py = (*y * display.height as f32).round() as c_int;
                    XTestFakeMotionEvent(self.dpy, self.screen, px, py, 0);
                    let btn = match button {
                        MouseButton::Left => 1,
                        MouseButton::Middle => 2,
                        MouseButton::Right => 3,
                        MouseButton::Back => 8,
                        MouseButton::Forward => 9,
                    };
                    XTestFakeButtonEvent(self.dpy, btn, Bool::from(*pressed), 0);
                }
                InputAction::PointerDragStart { button, x, y } => {
                    let px = (*x * display.width as f32).round() as c_int;
                    let py = (*y * display.height as f32).round() as c_int;
                    XTestFakeMotionEvent(self.dpy, self.screen, px, py, 0);
                    let btn = match button {
                        MouseButton::Left => 1,
                        MouseButton::Middle => 2,
                        MouseButton::Right => 3,
                        MouseButton::Back => 8,
                        MouseButton::Forward => 9,
                    };
                    XTestFakeButtonEvent(self.dpy, btn, 1, 0);
                }
                InputAction::Scroll { dx, dy } => {
                    let vbtn = if *dy > 0.0 { 4 } else { 5 };
                    let steps = (dy.abs() / 24.0).ceil().clamp(0.0, 8.0) as usize;
                    for _ in 0..steps {
                        XTestFakeButtonEvent(self.dpy, vbtn, 1, 0);
                        XTestFakeButtonEvent(self.dpy, vbtn, 0, 0);
                    }
                    let hbtn = if *dx > 0.0 { 7 } else { 6 };
                    let hsteps = (dx.abs() / 24.0).ceil().clamp(0.0, 8.0) as usize;
                    for _ in 0..hsteps {
                        XTestFakeButtonEvent(self.dpy, hbtn, 1, 0);
                        XTestFakeButtonEvent(self.dpy, hbtn, 0, 0);
                    }
                }
                InputAction::Key {
                    key,
                    pressed,
                    modifiers,
                } => {
                    if *pressed {
                        if modifiers & mods::CTRL != 0 {
                            self.press_keysym(0xffe3, true);
                        }
                        if modifiers & mods::ALT != 0 {
                            self.press_keysym(0xffe9, true);
                        }
                        if modifiers & mods::SHIFT != 0 {
                            self.press_keysym(0xffe1, true);
                        }
                    }
                    if let Some(sym) = key_to_keysym(*key) {
                        self.press_keysym(sym, *pressed);
                    }
                    if *pressed {
                        if modifiers & mods::SHIFT != 0 {
                            self.press_keysym(0xffe1, false);
                        }
                        if modifiers & mods::ALT != 0 {
                            self.press_keysym(0xffe9, false);
                        }
                        if modifiers & mods::CTRL != 0 {
                            self.press_keysym(0xffe3, false);
                        }
                    }
                }
                InputAction::Text { text } => {
                    let mut chars = text.chars().peekable();
                    while let Some(ch) = chars.next() {
                        match ch {
                            '\r' => {
                                if chars.peek() == Some(&'\n') {
                                    chars.next();
                                }
                                self.press_keysym(0xff0d, true);
                                self.press_keysym(0xff0d, false);
                            }
                            '\n' => {
                                self.press_keysym(0xff0d, true);
                                self.press_keysym(0xff0d, false);
                            }
                            '\t' => {
                                self.press_keysym(0xff09, true);
                                self.press_keysym(0xff09, false);
                            }
                            other => {
                                let sym = if other.is_ascii() {
                                    other as KeySym
                                } else {
                                    0x0100_0000 | other as KeySym
                                };
                                let kc = XKeysymToKeycode(self.dpy, sym);
                                if kc != 0 {
                                    let unshifted = XkbKeycodeToKeysym(self.dpy, kc, 0, 0);
                                    let shifted = XkbKeycodeToKeysym(self.dpy, kc, 0, 1);
                                    let need_shift = unshifted != sym && shifted == sym;
                                    if need_shift {
                                        self.press_keysym(0xffe1, true);
                                    }
                                    XTestFakeKeyEvent(self.dpy, kc as c_uint, 1, 0);
                                    XTestFakeKeyEvent(self.dpy, kc as c_uint, 0, 0);
                                    if need_shift {
                                        self.press_keysym(0xffe1, false);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            XFlush(self.dpy);
        }
    }
}

fn key_to_keysym(key: Key) -> Option<KeySym> {
    Some(match key {
        Key::Char(b) => b as KeySym,
        Key::Enter => 0xff0d,
        Key::Escape => 0xff1b,
        Key::Backspace => 0xff08,
        Key::Tab => 0xff09,
        Key::Space => 0x0020,
        Key::Delete => 0xffff,
        Key::Home => 0xff50,
        Key::End => 0xff57,
        Key::PageUp => 0xff55,
        Key::PageDown => 0xff56,
        Key::Left => 0xff51,
        Key::Up => 0xff52,
        Key::Right => 0xff53,
        Key::Down => 0xff54,
        Key::ShiftLeft => 0xffe1,
        Key::ShiftRight => 0xffe2,
        Key::ControlLeft => 0xffe3,
        Key::ControlRight => 0xffe4,
        Key::AltLeft => 0xffe9,
        Key::AltRight => 0xffea,
        Key::MetaLeft => 0xffeb,
        Key::MetaRight => 0xffec,
        Key::CapsLock => 0xffe5,
        Key::F1 => 0xffbe,
        Key::F2 => 0xffbf,
        Key::F3 => 0xffc0,
        Key::F4 => 0xffc1,
        Key::F5 => 0xffc2,
        Key::F6 => 0xffc3,
        Key::F7 => 0xffc4,
        Key::F8 => 0xffc5,
        Key::F9 => 0xffc6,
        Key::F10 => 0xffc7,
        Key::F11 => 0xffc8,
        Key::F12 => 0xffc9,
        Key::Raw(c) => c as KeySym,
    })
}

pub struct X11Cursor {
    dpy: *mut Display,
    root: Window,
    last_x: i32,
    last_y: i32,
    last_serial: c_ulong,
    seq: u32,
}

unsafe impl Send for X11Cursor {}

impl X11Cursor {
    pub fn new() -> Result<Self, String> {
        let dpy = open_display()?;
        unsafe {
            let screen = XDefaultScreen(dpy);
            let root = XRootWindow(dpy, screen);
            let mut ev = 0;
            let mut er = 0;
            if XFixesQueryExtension(dpy, &mut ev, &mut er) != 0 {
                XFixesSelectCursorInput(dpy, root, XFixesDisplayCursorNotifyMask);
            }
            Ok(Self {
                dpy,
                root,
                last_x: -1,
                last_y: -1,
                last_serial: 0,
                seq: 0,
            })
        }
    }
}

impl Drop for X11Cursor {
    fn drop(&mut self) {
        unsafe {
            XCloseDisplay(self.dpy);
        }
    }
}

impl CursorCapturer for X11Cursor {
    fn poll(&mut self, _display: &DisplayInfo) -> Option<(CursorPos, Option<CursorBitmapData>)> {
        unsafe {
            let mut root_ret = 0;
            let mut child_ret = 0;
            let mut rx = 0;
            let mut ry = 0;
            let mut wx = 0;
            let mut wy = 0;
            let mut mask = 0;
            if XQueryPointer(
                self.dpy,
                self.root,
                &mut root_ret,
                &mut child_ret,
                &mut rx,
                &mut ry,
                &mut wx,
                &mut wy,
                &mut mask,
            ) == 0
            {
                return None;
            }
            let img = XFixesGetCursorImage(self.dpy);
            let (serial, bitmap) = if !img.is_null() {
                let s = (*img).cursor_serial;
                let bmp = if s != self.last_serial && !(*img).pixels.is_null() {
                    let w = (*img).width as usize;
                    let h = (*img).height as usize;
                    let src = std::slice::from_raw_parts((*img).pixels, w * h);
                    let mut rgba = Vec::with_capacity(w * h * 4);
                    for &argb in src {
                        let a = ((argb >> 24) & 0xff) as u8;
                        let r = ((argb >> 16) & 0xff) as u8;
                        let g = ((argb >> 8) & 0xff) as u8;
                        let b = (argb & 0xff) as u8;
                        rgba.extend_from_slice(&[r, g, b, a]);
                    }
                    Some(CursorBitmapData {
                        id: s as u64,
                        width: w as u16,
                        height: h as u16,
                        hotspot_x: (*img).xhot as i16,
                        hotspot_y: (*img).yhot as i16,
                        rgba,
                    })
                } else {
                    None
                };
                XFree(img as *mut c_void);
                (s, bmp)
            } else {
                (self.last_serial, None)
            };

            if rx == self.last_x && ry == self.last_y && serial == self.last_serial && bitmap.is_none() {
                return None;
            }
            self.last_x = rx;
            self.last_y = ry;
            self.last_serial = serial;
            self.seq = self.seq.wrapping_add(1);
            Some((
                CursorPos {
                    seq: self.seq,
                    visible: true,
                    t_host_ns: now_ns(),
                    cursor_id: serial as u64,
                    x: rx,
                    y: ry,
                },
                bitmap,
            ))
        }
    }
}
