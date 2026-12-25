//! iOS `UIPasteboard` multi-format rich-text and PNG image read/write helper
//! (falls back to Cranpose's `ClipboardManager` for plain text when needed).

#[cfg(target_os = "ios")]
pub fn read_bundle() -> Vec<(String, Vec<u8>)> {
    use crandesk_host::clipboard::SUPPORTED_UTIS;
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};
    use std::ffi::{CStr, CString, c_char};

    unsafe extern "C" {
        fn UIImagePNGRepresentation(image: *mut AnyObject) -> *mut AnyObject;
    }

    autoreleasepool(|_| unsafe {
        let Some(pb_cls) = AnyClass::get(c"UIPasteboard") else {
            return Vec::new();
        };
        let Some(str_cls) = AnyClass::get(c"NSString") else {
            return Vec::new();
        };
        let pb: *mut AnyObject = msg_send![pb_cls, generalPasteboard];
        if pb.is_null() {
            return Vec::new();
        }
        let types: *mut AnyObject = msg_send![pb, pasteboardTypes];
        let mut present: Vec<String> = Vec::new();
        if !types.is_null() {
            let count: usize = msg_send![types, count];
            for i in 0..count {
                let obj: *mut AnyObject = msg_send![types, objectAtIndex: i];
                if obj.is_null() {
                    continue;
                }
                let utf8: *const c_char = msg_send![obj, UTF8String];
                if !utf8.is_null()
                    && let Ok(t) = CStr::from_ptr(utf8).to_str()
                {
                    present.push(t.to_owned());
                }
            }
        }
        let has = |uti: &str| present.iter().any(|t| t == uti);
        let mut items: Vec<(String, Vec<u8>)> = Vec::new();

        for &uti in SUPPORTED_UTIS {
            let Ok(c_uti) = CString::new(uti) else {
                continue;
            };
            let ns_uti: *mut AnyObject = msg_send![str_cls, stringWithUTF8String: c_uti.as_ptr()];
            if ns_uti.is_null() {
                continue;
            }
            if uti == "public.utf8-plain-text" {
                if has(uti) {
                    let s: *mut AnyObject = msg_send![pb, string];
                    if !s.is_null() {
                        let utf8: *const c_char = msg_send![s, UTF8String];
                        if !utf8.is_null()
                            && let Ok(txt) = CStr::from_ptr(utf8).to_str()
                            && !txt.is_empty()
                        {
                            items.push((uti.to_owned(), txt.as_bytes().to_vec()));
                            continue;
                        }
                    }
                    let raw: *mut AnyObject = msg_send![pb, dataForPasteboardType: ns_uti];
                    if let Some(bytes) = nsdata_to_vec(raw) {
                        items.push((uti.to_owned(), bytes));
                    }
                }
            } else if uti == "public.png" {
                if has("public.png") {
                    let raw: *mut AnyObject = msg_send![pb, dataForPasteboardType: ns_uti];
                    if let Some(bytes) = nsdata_to_vec(raw) {
                        items.push((uti.to_owned(), bytes));
                        continue;
                    }
                }
                // Fallback for non-PNG copied images (JPEG/HEIC from Photos).
                let has_images: bool = msg_send![pb, hasImages];
                if has_images {
                    let img: *mut AnyObject = msg_send![pb, image];
                    if !img.is_null() {
                        let data: *mut AnyObject = UIImagePNGRepresentation(img);
                        if let Some(bytes) = nsdata_to_vec(data) {
                            items.push((uti.to_owned(), bytes));
                        }
                    }
                }
            } else if has(uti) {
                let raw: *mut AnyObject = msg_send![pb, dataForPasteboardType: ns_uti];
                if let Some(bytes) = nsdata_to_vec(raw) {
                    items.push((uti.to_owned(), bytes));
                }
            }
        }
        items
    })
}

#[cfg(target_os = "ios")]
unsafe fn nsdata_to_vec(data: *mut objc2::runtime::AnyObject) -> Option<Vec<u8>> {
    use objc2::msg_send;
    use std::ffi::c_void;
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

#[cfg(target_os = "ios")]
pub fn write_png(png: &[u8]) {
    if png.is_empty() {
        return;
    }
    write_bundle(&[("public.png".to_owned(), png.to_vec())]);
}

#[cfg(target_os = "ios")]
pub fn write_bundle(items: &[(String, Vec<u8>)]) {
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};
    use std::ffi::{CString, c_void};

    const NS_UTF8_STRING_ENCODING: usize = 4;

    if items.is_empty() {
        return;
    }
    autoreleasepool(|_| unsafe {
        let Some(pb_cls) = AnyClass::get(c"UIPasteboard") else {
            return;
        };
        let Some(dict_cls) = AnyClass::get(c"NSMutableDictionary") else {
            return;
        };
        let Some(arr_cls) = AnyClass::get(c"NSArray") else {
            return;
        };
        let Some(data_cls) = AnyClass::get(c"NSData") else {
            return;
        };
        let Some(str_cls) = AnyClass::get(c"NSString") else {
            return;
        };
        let pb: *mut AnyObject = msg_send![pb_cls, generalPasteboard];
        if pb.is_null() {
            return;
        }
        let dict: *mut AnyObject = msg_send![dict_cls, dictionary];
        if dict.is_null() {
            return;
        }
        let mut added = 0usize;
        for (uti, bytes) in items {
            if bytes.is_empty() {
                continue;
            }
            let Ok(c_uti) = CString::new(uti.as_str()) else {
                continue;
            };
            let key: *mut AnyObject = msg_send![str_cls, stringWithUTF8String: c_uti.as_ptr()];
            if key.is_null() {
                continue;
            }
            let val: *mut AnyObject = if uti == "public.utf8-plain-text"
                && let Ok(txt) = std::str::from_utf8(bytes)
            {
                let alloc: *mut AnyObject = msg_send![str_cls, alloc];
                let init_s: *mut AnyObject = msg_send![
                    alloc,
                    initWithBytes: txt.as_ptr().cast::<c_void>(),
                    length: txt.len(),
                    encoding: NS_UTF8_STRING_ENCODING
                ];
                if init_s.is_null() {
                    std::ptr::null_mut()
                } else {
                    msg_send![init_s, autorelease]
                }
            } else {
                msg_send![
                    data_cls,
                    dataWithBytes: bytes.as_ptr().cast::<c_void>(),
                    length: bytes.len()
                ]
            };
            if !val.is_null() {
                let _: () = msg_send![dict, setObject: val, forKey: key];
                added += 1;
            }
        }
        if added > 0 {
            let arr: *mut AnyObject = msg_send![arr_cls, arrayWithObject: dict];
            let _: () = msg_send![pb, setItems: arr];
        }
    });
}

#[cfg(not(target_os = "ios"))]
pub fn read_bundle() -> Vec<(String, Vec<u8>)> {
    Vec::new()
}

#[cfg(not(target_os = "ios"))]
pub fn write_png(_png: &[u8]) {}

#[cfg(not(target_os = "ios"))]
pub fn write_bundle(_items: &[(String, Vec<u8>)]) {}
