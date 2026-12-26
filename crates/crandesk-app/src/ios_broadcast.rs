//! iOS in-app trigger for Apple's native `RPSystemBroadcastPickerView` so tapping "Share" in
//! the CranDesk lobby opens the ReplayKit broadcast sheet directly for `dev.crandesk.app.broadcast`.

#[cfg(target_os = "ios")]
pub fn trigger_broadcast_picker() -> Result<(), String> {
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use std::sync::atomic::{AtomicPtr, Ordering};

    // Keep the picker alive across taps so UIKit's async broadcast sheet never touches a
    // prematurely deallocated RPSystemBroadcastPickerView.
    static ACTIVE_PICKER: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());

    autoreleasepool(|_| unsafe {
        let _ = libc::dlopen(
            c"/System/Library/Frameworks/ReplayKit.framework/ReplayKit".as_ptr(),
            libc::RTLD_LAZY,
        );
        let Some(picker_cls) = AnyClass::get(c"RPSystemBroadcastPickerView") else {
            return Err("ReplayKit unavailable".into());
        };
        let Some(nsstring_cls) = AnyClass::get(c"NSString") else {
            return Err("NSString unavailable".into());
        };
        let Some(button_cls) = AnyClass::get(c"UIButton") else {
            return Err("UIButton unavailable".into());
        };
        let mut picker = ACTIVE_PICKER.load(Ordering::Acquire);
        if picker.is_null() {
            picker = msg_send![picker_cls, new];
            if picker.is_null() {
                return Err("failed to create RPSystemBroadcastPickerView".into());
            }
            let ext_id: *mut AnyObject = msg_send![
                nsstring_cls,
                stringWithUTF8String: c"dev.crandesk.app.broadcast".as_ptr()
            ];
            let _: () = msg_send![picker, setPreferredExtension: ext_id];
            let _: () = msg_send![picker, setShowsMicrophoneButton: Bool::NO];
            ACTIVE_PICKER.store(picker, Ordering::Release);
        }

        let subviews: *mut AnyObject = msg_send![picker, subviews];
        let count: usize = msg_send![subviews, count];
        let mut fired = false;
        for i in 0..count {
            let sub: *mut AnyObject = msg_send![subviews, objectAtIndex: i];
            let is_btn: Bool = msg_send![sub, isKindOfClass: button_cls];
            if is_btn.as_bool() {
                // UIControlEventTouchUpInside = 1 << 6 = 64
                let _: () = msg_send![sub, sendActionsForControlEvents: 64usize];
                fired = true;
                break;
            }
        }
        if fired {
            Ok(())
        } else {
            Err(
                "broadcast picker button not found (start from Control Center -> Screen Recording)"
                    .into(),
            )
        }
    })
}

#[cfg(not(target_os = "ios"))]
pub fn trigger_broadcast_picker() -> Result<(), String> {
    Err("iOS only".into())
}
