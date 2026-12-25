//! iOS `UIPasteboard` PNG image read/write helper (text uses Cranpose's `ClipboardManager`).

#[cfg(target_os = "ios")]
pub fn read_png() -> Option<Vec<u8>> {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    use std::ffi::c_void;

    unsafe extern "C" {
        fn UIImagePNGRepresentation(image: *mut AnyObject) -> *mut AnyObject;
    }

    unsafe {
        let pb_cls = AnyClass::get(c"UIPasteboard")?;
        let pb: *mut AnyObject = msg_send![pb_cls, generalPasteboard];
        if pb.is_null() {
            return None;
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
        Some(std::slice::from_raw_parts(bytes as *const u8, len).to_vec())
    }
}

#[cfg(target_os = "ios")]
pub fn write_png(png: &[u8]) {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};

    unsafe {
        let Some(pb_cls) = AnyClass::get(c"UIPasteboard") else {
            return;
        };
        let Some(img_cls) = AnyClass::get(c"UIImage") else {
            return;
        };
        let Some(data_cls) = AnyClass::get(c"NSData") else {
            return;
        };
        let pb: *mut AnyObject = msg_send![pb_cls, generalPasteboard];
        if pb.is_null() {
            return;
        }
        let data: *mut AnyObject =
            msg_send![data_cls, dataWithBytes: png.as_ptr(), length: png.len()];
        if data.is_null() {
            return;
        }
        let img: *mut AnyObject = msg_send![img_cls, imageWithData: data];
        if img.is_null() {
            return;
        }
        let _: () = msg_send![pb, setImage: img];
    }
}

#[cfg(not(target_os = "ios"))]
pub fn read_png() -> Option<Vec<u8>> {
    None
}

#[cfg(not(target_os = "ios"))]
pub fn write_png(_png: &[u8]) {}
