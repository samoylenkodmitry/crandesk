//! Cross-platform clipboard helpers supporting both UTF-8 text and PNG images.
//! Used by the headless host daemon and desktop/iOS viewer shells.

/// Clipboard payload transferred over CranDesk's sealed TCP control channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
}

/// Reads the highest-priority supported clipboard item (image PNG or UTF-8 text).
pub fn read_clipboard() -> Option<ClipboardPayload> {
    #[cfg(target_os = "macos")]
    {
        return macos::read();
    }
    #[cfg(target_os = "linux")]
    {
        return linux::read();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Writes UTF-8 text to the OS clipboard. Returns `true` if the pasteboard accepted it.
pub fn write_clipboard_text(text: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        return macos::write_text(text);
    }
    #[cfg(target_os = "linux")]
    {
        return linux::write_text(text);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = text;
        false
    }
}

/// Writes PNG image bytes to the OS clipboard. Returns `true` if the pasteboard accepted it.
pub fn write_clipboard_png(png: &[u8]) -> bool {
    #[cfg(target_os = "macos")]
    {
        return macos::write_png(png);
    }
    #[cfg(target_os = "linux")]
    {
        return linux::write_png(png);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = png;
        false
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::ClipboardPayload;
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;
    use std::ffi::{CStr, c_char, c_void};

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        static NSPasteboardTypePNG: *const AnyObject;
        static NSPasteboardTypeTIFF: *const AnyObject;
        static NSPasteboardTypeString: *const AnyObject;
    }

    const NS_BITMAP_IMAGE_FILE_TYPE_PNG: usize = 4;

    unsafe fn nsdata_to_vec(data: *mut AnyObject) -> Option<Vec<u8>> {
        if data.is_null() {
            return None;
        }
        let len: usize = unsafe { msg_send![data, length] };
        if len == 0 {
            return None;
        }
        let bytes: *const c_void = unsafe { msg_send![data, bytes] };
        if bytes.is_null() {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), len).to_vec() })
    }

    pub fn read() -> Option<ClipboardPayload> {
        // Direct in-process NSPasteboard access (~<1 ms, zero osascript/temp-file overhead).
        autoreleasepool(|_| unsafe {
            let pb_cls = AnyClass::get(c"NSPasteboard")?;
            let pb: *mut AnyObject = msg_send![pb_cls, generalPasteboard];
            read_from(pb)
        })
    }

    unsafe fn read_from(pb: *mut AnyObject) -> Option<ClipboardPayload> {
        if pb.is_null() {
            return None;
        }
        let types: *mut AnyObject = unsafe { msg_send![pb, types] };
        if types.is_null() {
            return None;
        }
        let count: usize = unsafe { msg_send![types, count] };
        let mut pick: Option<&'static str> = None;
        for i in 0..count {
            let item: *mut AnyObject = unsafe { msg_send![types, objectAtIndex: i] };
            if item.is_null() {
                continue;
            }
            let utf8: *const c_char = unsafe { msg_send![item, UTF8String] };
            if utf8.is_null() {
                continue;
            }
            if let Ok(t) = unsafe { CStr::from_ptr(utf8) }.to_str() {
                match t {
                    "public.png" => {
                        pick = Some("public.png");
                        break;
                    }
                    "public.tiff" => {
                        pick = Some("public.tiff");
                        break;
                    }
                    "public.utf8-plain-text" => {
                        pick = Some("public.utf8-plain-text");
                        break;
                    }
                    _ => {}
                }
            }
        }
        match pick {
            Some("public.png" | "public.tiff") => {
                let png_data: *mut AnyObject =
                    unsafe { msg_send![pb, dataForType: NSPasteboardTypePNG] };
                if let Some(bytes) = unsafe { nsdata_to_vec(png_data) } {
                    return Some(ClipboardPayload::ImagePng(bytes));
                }
                let tiff_data: *mut AnyObject =
                    unsafe { msg_send![pb, dataForType: NSPasteboardTypeTIFF] };
                if !tiff_data.is_null()
                    && let Some(rep_cls) = AnyClass::get(c"NSBitmapImageRep")
                    && let Some(dict_cls) = AnyClass::get(c"NSDictionary")
                {
                    let rep: *mut AnyObject =
                        unsafe { msg_send![rep_cls, imageRepWithData: tiff_data] };
                    if !rep.is_null() {
                        let props: *mut AnyObject = unsafe { msg_send![dict_cls, dictionary] };
                        let converted: *mut AnyObject = unsafe {
                            msg_send![
                                rep,
                                representationUsingType: NS_BITMAP_IMAGE_FILE_TYPE_PNG,
                                properties: props
                            ]
                        };
                        if let Some(bytes) = unsafe { nsdata_to_vec(converted) } {
                            return Some(ClipboardPayload::ImagePng(bytes));
                        }
                    }
                }
                None
            }
            Some("public.utf8-plain-text") => {
                let s: *mut AnyObject =
                    unsafe { msg_send![pb, stringForType: NSPasteboardTypeString] };
                if s.is_null() {
                    return None;
                }
                let utf8: *const c_char = unsafe { msg_send![s, UTF8String] };
                if utf8.is_null() {
                    return None;
                }
                unsafe { CStr::from_ptr(utf8) }
                    .to_str()
                    .ok()
                    .map(|txt| ClipboardPayload::Text(txt.to_owned()))
            }
            _ => None,
        }
    }

    pub fn write_text(text: &str) -> bool {
        autoreleasepool(|_| unsafe {
            let Some(pb_cls) = AnyClass::get(c"NSPasteboard") else {
                return false;
            };
            let pb: *mut AnyObject = msg_send![pb_cls, generalPasteboard];
            write_text_to(pb, text)
        })
    }

    unsafe fn write_text_to(pb: *mut AnyObject, text: &str) -> bool {
        if pb.is_null() {
            return false;
        }
        let ns = NSString::from_str(text);
        let ns_ptr = (&*ns as *const NSString).cast::<AnyObject>();
        let _: isize = unsafe { msg_send![pb, clearContents] };
        let ok: bool = unsafe { msg_send![pb, setString: ns_ptr, forType: NSPasteboardTypeString] };
        if !ok {
            log::warn!("NSPasteboard setString failed ({} bytes)", text.len());
        }
        ok
    }

    pub fn write_png(png: &[u8]) -> bool {
        if png.is_empty() {
            return false;
        }
        autoreleasepool(|_| unsafe {
            let Some(pb_cls) = AnyClass::get(c"NSPasteboard") else {
                return false;
            };
            let pb: *mut AnyObject = msg_send![pb_cls, generalPasteboard];
            write_png_to(pb, png)
        })
    }

    unsafe fn write_png_to(pb: *mut AnyObject, png: &[u8]) -> bool {
        if pb.is_null() || png.is_empty() {
            return false;
        }
        let Some(data_cls) = AnyClass::get(c"NSData") else {
            return false;
        };
        let data: *mut AnyObject = unsafe {
            msg_send![data_cls, dataWithBytes: png.as_ptr().cast::<c_void>(), length: png.len()]
        };
        if data.is_null() {
            return false;
        }
        let _: isize = unsafe { msg_send![pb, clearContents] };
        let ok: bool = unsafe { msg_send![pb, setData: data, forType: NSPasteboardTypePNG] };
        if !ok {
            log::warn!("NSPasteboard setData PNG failed ({} bytes)", png.len());
        }
        ok
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::Instant;

        #[test]
        fn nspasteboard_roundtrip_text_and_png_without_touching_general() {
            autoreleasepool(|_| unsafe {
                let pb_cls = AnyClass::get(c"NSPasteboard").expect("NSPasteboard class");
                let pb: *mut AnyObject = msg_send![pb_cls, pasteboardWithUniqueName];
                assert!(!pb.is_null());

                let t0 = Instant::now();
                assert!(write_text_to(pb, "hello crandesk"));
                assert_eq!(
                    read_from(pb),
                    Some(ClipboardPayload::Text("hello crandesk".into()))
                );
                let text_ms = t0.elapsed().as_secs_f32() * 1000.0;

                // Minimal valid 1x1 PNG bytes.
                let png: [u8; 67] = [
                    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d,
                    0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
                    0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00,
                    0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
                    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
                    0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
                ];
                let t1 = Instant::now();
                assert!(write_png_to(pb, &png));
                assert_eq!(read_from(pb), Some(ClipboardPayload::ImagePng(png.to_vec())));
                let png_ms = t1.elapsed().as_secs_f32() * 1000.0;

                // Copying text after an image must return text, not the stale image.
                assert!(write_text_to(pb, "after image"));
                assert_eq!(
                    read_from(pb),
                    Some(ClipboardPayload::Text("after image".into()))
                );

                // Ensure releaseGlobally cleans up the unique pasteboard.
                let _: () = msg_send![pb, releaseGlobally];
                eprintln!("NSPasteboard roundtrip: text={text_ms:.2}ms png={png_ms:.2}ms");
            });
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::ClipboardPayload;
    use std::io::Write;
    use std::process::{Command, Stdio};

    pub fn read() -> Option<ClipboardPayload> {
        if let Ok(out) = Command::new("wl-paste")
            .args(["--type", "image/png"])
            .output()
            && out.status.success()
            && !out.stdout.is_empty()
        {
            return Some(ClipboardPayload::ImagePng(out.stdout));
        }
        if let Ok(out) = Command::new("xclip")
            .args(["-o", "-selection", "clipboard", "-t", "image/png"])
            .output()
            && out.status.success()
            && out.stdout.starts_with(b"\x89PNG")
        {
            return Some(ClipboardPayload::ImagePng(out.stdout));
        }
        for (cmd, args) in [
            ("wl-paste", &["--no-newline"][..]),
            ("xclip", &["-o", "-selection", "clipboard"][..]),
            ("xsel", &["--clipboard", "--output"][..]),
        ] {
            if let Ok(out) = Command::new(cmd).args(args).output()
                && out.status.success()
            {
                return Some(ClipboardPayload::Text(
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                ));
            }
        }
        None
    }

    pub fn write_text(text: &str) -> bool {
        for (cmd, args) in [
            ("wl-copy", &[][..]),
            ("xclip", &["-i", "-selection", "clipboard"][..]),
            ("xsel", &["--clipboard", "--input"][..]),
        ] {
            if let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                if child.wait().is_ok_and(|s| s.success()) {
                    return true;
                }
            }
        }
        false
    }

    pub fn write_png(png: &[u8]) -> bool {
        for (cmd, args) in [
            ("wl-copy", &["--type", "image/png"][..]),
            ("xclip", &["-i", "-selection", "clipboard", "-t", "image/png"][..]),
        ] {
            if let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(png);
                }
                if child.wait().is_ok_and(|s| s.success()) {
                    return true;
                }
            }
        }
        false
    }
}
