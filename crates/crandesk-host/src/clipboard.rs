//! Cross-platform clipboard helpers supporting rich text (HTML, RTF, RTFD, URL),
//! plain UTF-8 text, and PNG images.

/// Maximum clipboard payload transferred over CranDesk's 16 MB sealed TCP control frame.
pub const MAX_CLIPBOARD_BYTES: usize = 14 * 1024 * 1024;

/// Canonical UTIs preserved across peers (in display/transfer preference order).
pub const SUPPORTED_UTIS: &[&str] = &[
    "public.html",
    "public.rtf",
    "com.apple.flat-rtfd",
    "public.utf8-plain-text",
    "public.url",
    "public.png",
];

/// Clipboard payload transferred over CranDesk's sealed TCP control channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
    /// Multi-format bundle `(uti, bytes)` keeping rich text, plain text, URL, and PNG together.
    Bundle(Vec<(String, Vec<u8>)>),
}

/// Converts a list of `(uti, bytes)` representations into the most compact wire payload,
/// staying backward-compatible with older peers for plain-text-only or PNG-only copies.
pub fn pack_bundle(items: Vec<(String, Vec<u8>)>) -> Option<ClipboardPayload> {
    let mut items = trim_bundle(items);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 {
        let (uti, bytes) = items.pop()?;
        if uti == "public.utf8-plain-text" {
            return match String::from_utf8(bytes) {
                Ok(s) => Some(ClipboardPayload::Text(s)),
                Err(e) => Some(ClipboardPayload::Bundle(vec![(uti, e.into_bytes())])),
            };
        }
        if uti == "public.png" {
            return Some(ClipboardPayload::ImagePng(bytes));
        }
        return Some(ClipboardPayload::Bundle(vec![(uti, bytes)]));
    }
    Some(ClipboardPayload::Bundle(items))
}

/// Deduplicates and keeps the highest-value representations within [`MAX_CLIPBOARD_BYTES`].
pub fn trim_bundle(items: Vec<(String, Vec<u8>)>) -> Vec<(String, Vec<u8>)> {
    let mut dedup: Vec<(String, Vec<u8>)> = Vec::with_capacity(items.len());
    for (uti, bytes) in items {
        if bytes.is_empty() || dedup.iter().any(|(u, _)| u == &uti) {
            continue;
        }
        dedup.push((uti, bytes));
    }
    let priority = |uti: &str| -> u8 {
        match uti {
            "public.utf8-plain-text" => 0,
            "public.url" => 1,
            "public.rtf" => 2,
            "public.html" => 3,
            "public.png" => 4,
            "com.apple.flat-rtfd" => 5,
            _ => 6,
        }
    };
    let mut total: usize = dedup.iter().map(|(_, b)| b.len()).sum();
    if total <= MAX_CLIPBOARD_BYTES {
        return dedup;
    }
    // Drop largest lowest-priority optional blobs first (e.g. RTFD/PNG) so rich/plain text survives.
    let mut order: Vec<usize> = (0..dedup.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse((priority(&dedup[i].0), dedup[i].1.len())));
    let mut drop_flags = vec![false; dedup.len()];
    for idx in order {
        if total <= MAX_CLIPBOARD_BYTES {
            break;
        }
        total = total.saturating_sub(dedup[idx].1.len());
        drop_flags[idx] = true;
    }
    dedup
        .into_iter()
        .enumerate()
        .filter_map(|(i, item)| (!drop_flags[i]).then_some(item))
        .collect()
}

/// Reads all supported representations from the OS clipboard.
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

/// Writes a multi-format rich-text/image bundle atomically to the OS clipboard.
pub fn write_clipboard_bundle(items: &[(String, Vec<u8>)]) -> bool {
    #[cfg(target_os = "macos")]
    {
        return macos::write_bundle(items);
    }
    #[cfg(target_os = "linux")]
    {
        return linux::write_bundle(items);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = items;
        false
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{ClipboardPayload, SUPPORTED_UTIS, pack_bundle};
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
        let mut present: Vec<String> = Vec::with_capacity(count);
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
                present.push(t.to_owned());
            }
        }
        let has = |uti: &str| present.iter().any(|t| t == uti);

        let mut items: Vec<(String, Vec<u8>)> = Vec::new();
        for &uti in SUPPORTED_UTIS {
            if uti == "public.utf8-plain-text" {
                if has(uti) {
                    let s: *mut AnyObject =
                        unsafe { msg_send![pb, stringForType: NSPasteboardTypeString] };
                    if !s.is_null() {
                        let utf8: *const c_char = unsafe { msg_send![s, UTF8String] };
                        if !utf8.is_null()
                            && let Ok(txt) = unsafe { CStr::from_ptr(utf8) }.to_str()
                            && !txt.is_empty()
                        {
                            items.push((uti.to_owned(), txt.as_bytes().to_vec()));
                        }
                    }
                }
            } else if uti == "public.png" {
                if has("public.png") {
                    let png_data: *mut AnyObject =
                        unsafe { msg_send![pb, dataForType: NSPasteboardTypePNG] };
                    if let Some(bytes) = unsafe { nsdata_to_vec(png_data) } {
                        items.push(("public.png".to_owned(), bytes));
                        continue;
                    }
                }
                if has("public.tiff") {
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
                                items.push(("public.png".to_owned(), bytes));
                            }
                        }
                    }
                }
            } else if has(uti) {
                let ns_uti = NSString::from_str(uti);
                let uti_ptr = (&*ns_uti as *const NSString).cast::<AnyObject>();
                let data: *mut AnyObject = unsafe { msg_send![pb, dataForType: uti_ptr] };
                if let Some(bytes) = unsafe { nsdata_to_vec(data) } {
                    items.push((uti.to_owned(), bytes));
                }
            }
        }
        pack_bundle(items)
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

    pub fn write_bundle(items: &[(String, Vec<u8>)]) -> bool {
        if items.is_empty() {
            return false;
        }
        autoreleasepool(|_| unsafe {
            let Some(pb_cls) = AnyClass::get(c"NSPasteboard") else {
                return false;
            };
            let pb: *mut AnyObject = msg_send![pb_cls, generalPasteboard];
            write_bundle_to(pb, items)
        })
    }

    unsafe fn write_bundle_to(pb: *mut AnyObject, items: &[(String, Vec<u8>)]) -> bool {
        if pb.is_null() || items.is_empty() {
            return false;
        }
        let Some(item_cls) = AnyClass::get(c"NSPasteboardItem") else {
            return false;
        };
        let Some(arr_cls) = AnyClass::get(c"NSArray") else {
            return false;
        };
        let Some(data_cls) = AnyClass::get(c"NSData") else {
            return false;
        };
        let alloc: *mut AnyObject = unsafe { msg_send![item_cls, alloc] };
        if alloc.is_null() {
            return false;
        }
        let init_obj: *mut AnyObject = unsafe { msg_send![alloc, init] };
        if init_obj.is_null() {
            return false;
        }
        let item: *mut AnyObject = unsafe { msg_send![init_obj, autorelease] };
        let mut added = 0usize;
        for (uti, bytes) in items {
            if bytes.is_empty() {
                continue;
            }
            let ns_uti = NSString::from_str(uti);
            let uti_ptr = (&*ns_uti as *const NSString).cast::<AnyObject>();
            let ok: bool = if uti == "public.utf8-plain-text"
                && let Ok(txt) = std::str::from_utf8(bytes)
            {
                let ns_val = NSString::from_str(txt);
                let val_ptr = (&*ns_val as *const NSString).cast::<AnyObject>();
                unsafe { msg_send![item, setString: val_ptr, forType: uti_ptr] }
            } else {
                let data: *mut AnyObject = unsafe {
                    msg_send![
                        data_cls,
                        dataWithBytes: bytes.as_ptr().cast::<c_void>(),
                        length: bytes.len()
                    ]
                };
                if data.is_null() {
                    false
                } else {
                    unsafe { msg_send![item, setData: data, forType: uti_ptr] }
                }
            };
            if ok {
                added += 1;
            } else {
                log::warn!("NSPasteboardItem set failed for {uti} ({} bytes)", bytes.len());
            }
        }
        if added == 0 {
            return false;
        }
        // Write all representations atomically inside a single NSPasteboardItem so apps pick the richest format.
        let arr: *mut AnyObject = unsafe { msg_send![arr_cls, arrayWithObject: item] };
        let _: isize = unsafe { msg_send![pb, clearContents] };
        let ok: bool = unsafe { msg_send![pb, writeObjects: arr] };
        if !ok {
            log::warn!("NSPasteboard writeObjects failed ({added} formats)");
        }
        ok
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::Instant;

        #[test]
        fn nspasteboard_roundtrip_text_png_and_richtext_bundle() {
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

                // Rich-text bundle (HTML + RTF + plain text) must stay intact atomically.
                let bundle = vec![
                    ("public.html".to_owned(), b"<b>Hello</b> <a href=\"https://example.com\">world</a>".to_vec()),
                    ("public.rtf".to_owned(), br"{\rtf1\ansi {\b Hello} world}".to_vec()),
                    ("public.utf8-plain-text".to_owned(), b"Hello world".to_vec()),
                ];
                let t2 = Instant::now();
                assert!(write_bundle_to(pb, &bundle));
                assert_eq!(read_from(pb), Some(ClipboardPayload::Bundle(bundle)));
                let rich_ms = t2.elapsed().as_secs_f32() * 1000.0;

                // Copying text after rich text must return text only.
                assert!(write_text_to(pb, "after rich"));
                assert_eq!(
                    read_from(pb),
                    Some(ClipboardPayload::Text("after rich".into()))
                );

                // Ensure releaseGlobally cleans up the unique pasteboard.
                let _: () = msg_send![pb, releaseGlobally];
                eprintln!(
                    "NSPasteboard roundtrip: text={text_ms:.2}ms png={png_ms:.2}ms rich={rich_ms:.2}ms"
                );
            });
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{ClipboardPayload, pack_bundle};
    use std::io::Write;
    use std::process::{Command, Stdio};

    pub fn read() -> Option<ClipboardPayload> {
        let mut items: Vec<(String, Vec<u8>)> = Vec::new();
        if let Ok(list) = Command::new("wl-paste").arg("--list-types").output()
            && list.status.success()
        {
            let mut wl_items: Vec<(String, Vec<u8>)> = Vec::new();
            let types = String::from_utf8_lossy(&list.stdout);
            let has = |mime: &str| types.lines().any(|l| l.trim() == mime);
            for (mime, uti) in [
                ("text/html", "public.html"),
                ("text/rtf", "public.rtf"),
                ("application/rtf", "public.rtf"),
                ("text/plain;charset=utf-8", "public.utf8-plain-text"),
                ("text/plain", "public.utf8-plain-text"),
                ("image/png", "public.png"),
            ] {
                if !has(mime) || wl_items.iter().any(|(u, _)| u == uti) {
                    continue;
                }
                if let Ok(out) = Command::new("wl-paste")
                    .args(["--no-newline", "--type", mime])
                    .output()
                    && out.status.success()
                    && !out.stdout.is_empty()
                {
                    wl_items.push((uti.to_owned(), out.stdout));
                }
            }
            if let Some(p) = pack_bundle(wl_items) {
                return Some(p);
            }
        }
        // X11 fallback
        for (mime, uti) in [
            ("text/html", "public.html"),
            ("text/rtf", "public.rtf"),
            ("image/png", "public.png"),
        ] {
            if let Ok(out) = Command::new("xclip")
                .args(["-o", "-selection", "clipboard", "-t", mime])
                .output()
                && out.status.success()
                && !out.stdout.is_empty()
                && (uti != "public.png" || out.stdout.starts_with(b"\x89PNG"))
            {
                items.push((uti.to_owned(), out.stdout));
            }
        }
        for (cmd, args) in [
            ("xclip", &["-o", "-selection", "clipboard"][..]),
            ("xsel", &["--clipboard", "--output"][..]),
        ] {
            if let Ok(out) = Command::new(cmd).args(args).output()
                && out.status.success()
                && !out.stdout.is_empty()
            {
                items.push(("public.utf8-plain-text".to_owned(), out.stdout));
                break;
            }
        }
        pack_bundle(items)
    }

    pub fn write_text(text: &str) -> bool {
        write_mime("text/plain;charset=utf-8", text.as_bytes())
    }

    pub fn write_png(png: &[u8]) -> bool {
        write_mime("image/png", png)
    }

    pub fn write_bundle(items: &[(String, Vec<u8>)]) -> bool {
        // `wl-copy`/`xclip` serve a single MIME per invocation: pick PNG if image-only,
        // otherwise plain text (keeping terminals/editors working) or HTML if no plain text exists.
        let find = |uti: &str| items.iter().find(|(u, _)| u == uti).map(|(_, b)| b.as_slice());
        if let Some(png) = find("public.png")
            && find("public.utf8-plain-text").is_none()
            && find("public.html").is_none()
        {
            return write_mime("image/png", png);
        }
        if let Some(plain) = find("public.utf8-plain-text") {
            return write_mime("text/plain;charset=utf-8", plain);
        }
        if let Some(html) = find("public.html") {
            return write_mime("text/html", html);
        }
        if let Some(rtf) = find("public.rtf") {
            return write_mime("text/rtf", rtf);
        }
        if let Some(png) = find("public.png") {
            return write_mime("image/png", png);
        }
        false
    }

    fn write_mime(mime: &str, bytes: &[u8]) -> bool {
        let mut candidates: Vec<(&str, Vec<&str>)> = vec![
            ("wl-copy", vec!["--type", mime]),
            ("xclip", vec!["-i", "-selection", "clipboard", "-t", mime]),
        ];
        if mime.starts_with("text/plain") {
            candidates.push(("xsel", vec!["--clipboard", "--input"]));
        }
        for (cmd, args) in candidates {
            if let Ok(mut child) = Command::new(cmd).args(&args).stdin(Stdio::piped()).spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(bytes);
                }
                if child.wait().is_ok_and(|s| s.success()) {
                    return true;
                }
            }
        }
        false
    }
}
