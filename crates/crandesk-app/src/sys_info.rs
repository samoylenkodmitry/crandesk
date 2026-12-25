//! Runtime host metadata and zero-hardcode Tailscale peer discovery.

use std::net::{IpAddr, SocketAddr};

/// Discovered online Tailscale peer (IPv4 address + display name).
#[derive(Clone, Debug)]
pub struct TailscalePeer {
    pub name: String,
    pub ip: IpAddr,
}

/// Returns this machine's human-readable hostname without hardcoding any machine names.
pub fn local_hostname() -> String {
    #[cfg(target_os = "ios")]
    {
        use objc2::msg_send;
        use objc2::rc::autoreleasepool;
        use objc2::runtime::{AnyClass, AnyObject};
        use std::ffi::{CStr, c_char};
        let ios_name = autoreleasepool(|_| unsafe {
            let cls = AnyClass::get(c"UIDevice")?;
            let dev: *mut AnyObject = msg_send![cls, currentDevice];
            if dev.is_null() {
                return None;
            }
            for sel_name in ["name", "model"] {
                let s: *mut AnyObject = if sel_name == "name" {
                    msg_send![dev, name]
                } else {
                    msg_send![dev, model]
                };
                if !s.is_null() {
                    let utf8: *const c_char = msg_send![s, UTF8String];
                    if !utf8.is_null()
                        && let Ok(txt) = CStr::from_ptr(utf8).to_str()
                    {
                        let trimmed = txt.trim();
                        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("localhost") {
                            return Some(trimmed.to_owned());
                        }
                    }
                }
            }
            None
        });
        if let Some(name) = ios_name {
            return name;
        }
        return "iPhone".into();
    }
    #[cfg(target_os = "android")]
    {
        unsafe extern "C" {
            fn __system_property_get(
                name: *const libc::c_char,
                value: *mut libc::c_char,
            ) -> libc::c_int;
        }
        // SAFETY: Android's Bionic libc provides __system_property_get with PROP_VALUE_MAX = 92.
        let mut buf = [0u8; 92];
        let len = unsafe {
            __system_property_get(
                c"ro.product.model".as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
            )
        };
        if len > 0
            && let Ok(s) = std::str::from_utf8(&buf[..len as usize])
        {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    #[cfg(all(unix, not(target_os = "ios")))]
    {
        let mut buf = [0u8; 256];
        // SAFETY: POSIX gethostname writes a NUL-terminated string up to buf.len().
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..end]) {
                let trimmed = s.trim().trim_end_matches(".local");
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
        }
    }
    #[cfg(not(target_os = "ios"))]
    {
        std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "crandesk-node".into())
    }
}

/// Queries the local `tailscale` CLI (when installed on macOS/Linux) for online peer IPs.
/// Returns an empty list on mobile or when Tailscale is absent/offline.
pub fn tailscale_peers() -> Vec<TailscalePeer> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let out = std::process::Command::new("tailscale")
            .args(["status", "--json"])
            .output();
        let Ok(out) = out else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
            return Vec::new();
        };
        let Some(peers) = val.get("Peer").and_then(|p| p.as_object()) else {
            return Vec::new();
        };
        let mut result = Vec::new();
        for (_id, p) in peers {
            if !p.get("Online").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            let name = p
                .get("HostName")
                .and_then(|v| v.as_str())
                .unwrap_or("peer")
                .to_owned();
            let Some(ips) = p.get("TailscaleIPs").and_then(|v| v.as_array()) else {
                continue;
            };
            let Some(ip) = ips
                .iter()
                .filter_map(|v| v.as_str())
                .filter_map(|s| s.parse::<IpAddr>().ok())
                .find(|ip| ip.is_ipv4())
            else {
                continue;
            };
            result.push(TailscalePeer { name, ip });
        }
        result
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// Measures a quick UDP probe RTT (in ms) to `addr` during lobby discovery.
pub fn probe_rtt_ms(addr: SocketAddr, timeout: std::time::Duration) -> Option<f32> {
    let t0 = std::time::Instant::now();
    let _ = crandesk_proto::discovery::probe_direct(addr, timeout)?;
    Some(t0.elapsed().as_secs_f32() * 1000.0)
}
