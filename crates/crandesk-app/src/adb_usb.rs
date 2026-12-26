//! Desktop (macOS / Linux) ADB launcher for Variant 2 (`CranDeskShellMain`) Android hosts.
//!
//! Discovers connected Android phones/tablets via `adb devices -l` and starts the shell-privileged
//! `CranDeskShellMain` daemon (hardware virtual display capture + `InputManager.injectInputEvent`
//! with zero consent popups) pre-trusting this computer's public key, then returns `<wifi_ip>:9972`
//! for instant 1-click connection from the CranDesk Lobby.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use crandesk_proto::discovery::probe_direct;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

pub const ADB_SHELL_HOST_PORT: u16 = 9972;

/// One connected ADB Android phone or tablet ready for 1-click Variant 2 remote control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbAndroidDevice {
    pub serial: String,
    pub model: String,
    pub transport: String,
}

/// Locates `adb` on `PATH` or standard macOS/Linux SDK/Homebrew locations (works even when
/// launched from Finder/Spotlight `.app` bundles with a minimal `PATH`).
pub fn find_adb() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = vec![PathBuf::from("adb")];
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(&home);
        candidates.push(h.join("Library/Android/sdk/platform-tools/adb"));
        candidates.push(h.join("Android/Sdk/platform-tools/adb"));
        candidates.push(h.join(".local/bin/adb"));
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from("/opt/homebrew/bin/adb"));
        candidates.push(PathBuf::from("/usr/local/bin/adb"));
    }
    #[cfg(target_os = "linux")]
    {
        candidates.push(PathBuf::from("/usr/bin/adb"));
        candidates.push(PathBuf::from("/usr/local/bin/adb"));
    }
    for bin in candidates {
        if let Ok(out) = Command::new(&bin).arg("version").output()
            && out.status.success()
        {
            return Some(bin);
        }
    }
    None
}

fn is_non_phone_or_tablet(model: &str, device: &str, product: &str) -> bool {
    let combined = format!("{model} {device} {product}").to_ascii_lowercase();
    for skip in [
        "watch", "wear", "quest", "eureka", "mitv", "aft", "chromecast", "tv", "glasses", "eos",
        "selene_watch",
    ] {
        if combined.contains(skip) {
            return true;
        }
    }
    false
}

/// Fast (~20 ms) discovery of connected Android phones and tablets over USB or ADB Wi-Fi.
pub fn discover_adb_devices() -> Vec<UsbAndroidDevice> {
    let Some(adb) = find_adb() else {
        return Vec::new();
    };
    let Ok(out) = Command::new(&adb).args(["devices", "-l"]).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut raw: Vec<(bool, String, UsbAndroidDevice)> = Vec::new();
    for line in text.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        if state != "device" {
            continue;
        }
        let mut model = String::new();
        let mut device = String::new();
        let mut product = String::new();
        for tok in parts {
            if let Some(v) = tok.strip_prefix("model:") {
                model = v.replace('_', " ");
            } else if let Some(v) = tok.strip_prefix("device:") {
                device = v.to_owned();
            } else if let Some(v) = tok.strip_prefix("product:") {
                product = v.to_owned();
            }
        }
        if is_non_phone_or_tablet(&model, &device, &product) {
            continue;
        }
        let is_wireless = serial.contains(':') || serial.contains("_adb-tls-connect");
        let display_model = if !model.is_empty() {
            model.clone()
        } else if !device.is_empty() {
            device.clone()
        } else {
            serial.to_owned()
        };
        let dedup_key = if !device.is_empty() {
            format!("{device}:{display_model}")
        } else {
            serial.to_owned()
        };
        raw.push((
            is_wireless,
            dedup_key,
            UsbAndroidDevice {
                serial: serial.to_owned(),
                model: display_model,
                transport: if is_wireless {
                    "ADB Wi-Fi".to_owned()
                } else {
                    "USB ADB".to_owned()
                },
            },
        ));
    }

    // Prefer physical USB over wireless ADB if the same phone/tablet is connected on both.
    raw.sort_by_key(|(is_wireless, _, _)| *is_wireless);
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for (_, key, dev) in raw {
        if seen.insert(key) {
            result.push(dev);
        }
    }
    result
}

fn query_device_lan_ip(adb: &PathBuf, serial: &str) -> Option<Ipv4Addr> {
    // Primary: kernel source route to internet -> gives active LAN Wi-Fi/Ethernet IPv4 cleanly.
    if let Ok(out) = Command::new(adb)
        .args(["-s", serial, "shell", "ip", "-4", "route", "get", "1.1.1.1"])
        .output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout);
        let tokens: Vec<&str> = s.split_whitespace().collect();
        for w in tokens.windows(2) {
            if w[0] == "src"
                && let Ok(ip) = w[1].parse::<Ipv4Addr>()
                && !ip.is_loopback()
                && !ip.is_unspecified()
            {
                return Some(ip);
            }
        }
    }
    // Fallback: parse `ip -4 addr show wlan0`.
    if let Ok(out) = Command::new(adb)
        .args(["-s", serial, "shell", "ip", "-4", "addr", "show", "wlan0"])
        .output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout);
        for tok in s.split_whitespace() {
            if let Some((ip_str, _)) = tok.split_once('/')
                && let Ok(ip) = ip_str.parse::<Ipv4Addr>()
                && !ip.is_loopback()
                && !ip.is_unspecified()
            {
                return Some(ip);
            }
        }
    }
    None
}

/// Launches (or restarts) `CranDeskShellMain` on the selected ADB Android device on port `9972`,
/// pre-trusting `trust_pubkey_hex` with full remote input control, waits until it answers `CRDK`
/// discovery, and returns `<lan_ip>:9972`.
pub fn launch_shell_host(
    serial: &str,
    model: &str,
    trust_pubkey_hex: &str,
) -> Result<String, String> {
    let adb = find_adb().ok_or_else(|| "adb not found on PATH or Android SDK".to_owned())?;

    // 1. Verify CranDesk APK is installed on the target device.
    let pm_out = Command::new(&adb)
        .args(["-s", serial, "shell", "pm", "path", "dev.crandesk.app"])
        .output()
        .map_err(|e| format!("adb pm path failed: {e}"))?;
    let apk_path = String::from_utf8_lossy(&pm_out.stdout)
        .lines()
        .find_map(|l| l.trim().strip_prefix("package:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            format!("CranDesk APK is not installed on {model} — install CranDesk on Android first")
        })?;

    // 2. Determine the device's LAN Wi-Fi IPv4 address for direct TCP+UDP streaming.
    let wifi_ip = query_device_lan_ip(&adb, serial).ok_or_else(|| {
        format!("{model} has no Wi-Fi/LAN IPv4 address — connect it to the same Wi-Fi network")
    })?;

    let safe_name: String = model
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '+'))
        .take(36)
        .collect();
    let host_name = if safe_name.trim().is_empty() {
        "Android".to_owned()
    } else {
        safe_name.trim().to_owned()
    };

    // 3. Stop any stale CranDeskShellMain in a separate shell call (bracketed `[C]` avoids matching
    //    our own shell cmdline) and detach a fresh instance with `setsid` so it survives adb exit.
    let _ = Command::new(&adb)
        .args([
            "-s",
            serial,
            "shell",
            "pkill -f '[C]ranDeskShellMain' >/dev/null 2>&1 || true",
        ])
        .output();
    let _ = Command::new(&adb)
        .args([
            "-s",
            serial,
            "shell",
            "appops set dev.crandesk.app ACCESS_RESTRICTED_SETTINGS allow >/dev/null 2>&1 || true",
        ])
        .output();
    std::thread::sleep(Duration::from_millis(180));

    let shell_cmd = format!(
        "setsid sh -c 'CLASSPATH={apk_path} app_process /system/bin dev.crandesk.app.CranDeskShellMain \
           --port {ADB_SHELL_HOST_PORT} --name \"{host_name}\" --trust-pubkey \"{trust_pubkey_hex}\" \
           >/data/local/tmp/crandesk-shell.log 2>&1' </dev/null >/dev/null 2>&1 &"
    );
    let launch = Command::new(&adb)
        .args(["-s", serial, "shell", &shell_cmd])
        .output()
        .map_err(|e| format!("adb launch CranDeskShellMain failed: {e}"))?;
    if !launch.status.success() {
        let err = String::from_utf8_lossy(&launch.stderr);
        return Err(format!("Failed to start CranDeskShellMain: {}", err.trim()));
    }

    // 4. Wait up to 4.5 s for the shell host to report READY on LAN UDP discovery.
    let target = SocketAddr::new(IpAddr::V4(wifi_ip), ADB_SHELL_HOST_PORT);
    let deadline = Instant::now() + Duration::from_millis(4500);
    while Instant::now() < deadline {
        if probe_direct(target, Duration::from_millis(220)).is_some() {
            return Ok(target.to_string());
        }
        std::thread::sleep(Duration::from_millis(120));
    }

    // Pull tail of device log for actionable diagnostics if startup failed.
    let log_tail = Command::new(&adb)
        .args([
            "-s",
            serial,
            "shell",
            "tail",
            "-n",
            "8",
            "/data/local/tmp/crandesk-shell.log",
        ])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    if log_tail.is_empty() {
        Err(format!(
            "CranDeskShellMain started on {model} ({target}) but did not answer LAN probe"
        ))
    } else {
        Err(format!("CranDeskShellMain did not start cleanly: {log_tail}"))
    }
}
