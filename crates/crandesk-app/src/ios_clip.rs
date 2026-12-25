//! iOS `UIPasteboard` PNG image read/write helper (text uses Cranpose's `ClipboardManager`).

#[cfg(target_os = "ios")]
pub fn read_png() -> Option<Vec<u8>> {
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};
    use std::ffi::c_void;

    unsafe extern "C" {
        fn UIImagePNGRepresentation(image: *mut AnyObject) -> *mut AnyObject;
    }

    autoreleasepool(|_| unsafe {
        let pb_cls = AnyClass::get(c"UIPasteboard")?;
        let pb: *mut AnyObject = msg_send![pb_cls, generalPasteboard];
        if pb.is_null() {
            return None;
        }
        // Fast path: read raw PNG bytes directly without decoding/re-encoding UIImage.
        if let Some(str_cls) = AnyClass::get(c"NSString") {
            let uti: *mut AnyObject =
                msg_send![str_cls, stringWithUTF8String: c"public.png".as_ptr()];
            if !uti.is_null() {
                let raw: *mut AnyObject = msg_send![pb, dataForPasteboardType: uti];
                if !raw.is_null() {
                    let len: usize = msg_send![raw, length];
                    if len > 0 {
                        let bytes: *const c_void = msg_send![raw, bytes];
                        if !bytes.is_null() {
                            return Some(
                                std::slice::from_raw_parts(bytes.cast::<u8>(), len).to_vec(),
                            );
                        }
                    }
                }
            }
        }
        let img: *mut AnyObject = msg_send![pb, image];
        if img.is_null() {
            return None;
        }
        let data: *mut AnyObject = UIImagePNGRepresentation(img);
        if data.is_null() {
            return None;
        }
        let len: usize = msg_send![data, length];
        if len == 0 {
            return None;
        }
        let bytes: *const c_void = msg_send![data, bytes];
        if bytes.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts(bytes.cast::<u8>(), len).to_vec())
    })
}

#[cfg(target_os = "ios")]
pub fn write_png(png: &[u8]) {
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};

    if png.is_empty() {
        return;
    }
    autoreleasepool(|_| unsafe {
        let Some(pb_cls) = AnyClass::get(c"UIPasteboard") else {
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
        let data: *mut AnyObject = msg_send![
            data_cls,
            dataWithBytes: png.as_ptr().cast::<std::ffi::c_void>(),
            length: png.len()
        ];
        if data.is_null() {
            return;
        }
        let uti: *mut AnyObject =
            msg_send![str_cls, stringWithUTF8String: c"public.png".as_ptr()];
        if uti.is_null() {
            return;
        }
        let _: () = msg_send![pb, setData: data, forPasteboardType: uti];
    });
}

#[cfg(not(target_os = "ios"))]
pub fn read_png() -> Option<Vec<u8>> {
    None
}

#[cfg(not(target_os = "ios"))]
pub fn write_png(_png: &[u8]) {}
