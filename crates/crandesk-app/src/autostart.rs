//! OS login autostart management for CranDesk (`macOS` LaunchAgent + `Linux` XDG autostart).
//!
//! Starts CranDesk directly in `--tray` mode on user login so the persistent tray icon and
//! host sharing are immediately available without popping up a window until requested.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
const MACOS_AGENT_LABEL: &str = "dev.crandesk.app";
#[cfg(target_os = "macos")]
const MACOS_LEGACY_HOST_LABEL: &str = "dev.crandesk.host";

/// Returns whether this platform exposes a user-facing Start at Login toggle.
pub fn is_supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

/// Returns whether CranDesk is currently configured to launch at login.
pub fn is_enabled() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_plist_path().is_some_and(|p| p.is_file())
    }
    #[cfg(target_os = "linux")]
    {
        linux_autostart_path().is_some_and(|p| p.is_file())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// Enables or disables starting CranDesk in persistent tray mode (`--tray`) on user login.
pub fn set_enabled(enable: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        set_enabled_macos(enable)
    }
    #[cfg(target_os = "linux")]
    {
        set_enabled_linux(enable)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = enable;
        Err("Autostart is only supported on desktop platforms.".into())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn macos_plist_path() -> Option<PathBuf> {
    Some(
        home_dir()?
            .join("Library/LaunchAgents")
            .join(format!("{MACOS_AGENT_LABEL}.plist")),
    )
}

#[cfg(target_os = "macos")]
fn macos_legacy_host_plist_path() -> Option<PathBuf> {
    Some(
        home_dir()?
            .join("Library/LaunchAgents")
            .join(format!("{MACOS_LEGACY_HOST_LABEL}.plist")),
    )
}

#[cfg(target_os = "macos")]
fn resolve_macos_executable() -> Result<PathBuf, String> {
    let app_bin = PathBuf::from("/Applications/CranDesk.app/Contents/MacOS/CranDesk");
    if app_bin.is_file() {
        return Ok(app_bin);
    }
    std::env::current_exe().map_err(|e| format!("resolve executable: {e}"))
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn render_macos_plist(exe: &std::path::Path, log_dir: &std::path::Path) -> String {
    let exe_esc = xml_escape(&exe.to_string_lossy());
    let out_esc = xml_escape(&log_dir.join("tray.out.log").to_string_lossy());
    let err_esc = xml_escape(&log_dir.join("tray.err.log").to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.crandesk.app</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_esc}</string>
        <string>--tray</string>
    </array>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>StandardOutPath</key>
    <string>{out_esc}</string>
    <key>StandardErrorPath</key>
    <string>{err_esc}</string>
</dict>
</plist>
"#
    )
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(target_os = "macos")]
fn set_enabled_macos(enable: bool) -> Result<(), String> {
    let plist_path = macos_plist_path().ok_or_else(|| "HOME is not set".to_string())?;
    let home = home_dir().ok_or_else(|| "HOME is not set".to_string())?;
    let log_dir = home.join("Library/Logs/CranDesk");

    if enable {
        if let Some(parent) = plist_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir LaunchAgents: {e}"))?;
        }
        let _ = std::fs::create_dir_all(&log_dir);
        let exe = resolve_macos_executable()?;
        let plist = render_macos_plist(&exe, &log_dir);
        std::fs::write(&plist_path, plist).map_err(|e| format!("write LaunchAgent: {e}"))?;

        // Retire any legacy headless `dev.crandesk.host` LaunchAgent so port 9970 never
        // collides on next login now that the persistent tray app owns sharing.
        if let Some(legacy) = macos_legacy_host_plist_path()
            && legacy.is_file()
        {
            let uid = unsafe { libc::getuid() };
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &format!("gui/{uid}"), &legacy.to_string_lossy()])
                .output();
            let _ = std::fs::remove_file(&legacy);
        }
        // Clear any prior launchd disabled override without re-launching a duplicate right now.
        let uid = unsafe { libc::getuid() };
        let _ = std::process::Command::new("launchctl")
            .args(["enable", &format!("gui/{uid}/{MACOS_AGENT_LABEL}")])
            .output();
    } else if plist_path.exists() {
        // Delete the plist cleanly without booting out our own currently running GUI process.
        std::fs::remove_file(&plist_path).map_err(|e| format!("remove LaunchAgent: {e}"))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn xdg_config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(home_dir()?.join(".config")))
}

#[cfg(target_os = "linux")]
fn xdg_data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(home_dir()?.join(".local/share")))
}

#[cfg(target_os = "linux")]
fn linux_autostart_path() -> Option<PathBuf> {
    Some(xdg_config_home()?.join("autostart/crandesk.desktop"))
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn render_linux_desktop_entry(exe: &std::path::Path, tray_args: bool) -> String {
    let exe_str = exe.to_string_lossy();
    let quoted = if exe_str.contains(' ') {
        format!("\"{exe_str}\"")
    } else {
        exe_str.into_owned()
    };
    let exec = if tray_args {
        format!("{quoted} --tray")
    } else {
        quoted
    };
    let mut out = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=CranDesk\n\
         Comment=Ultra-low-latency direct remote desktop\n\
         Exec={exec}\n\
         Icon=crandesk\n\
         Terminal=false\n\
         Categories=Network;RemoteAccess;\n"
    );
    if tray_args {
        out.push_str("X-GNOME-Autostart-enabled=true\n");
    }
    out
}

#[cfg(target_os = "linux")]
pub fn install_linux_launcher_assets() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(data_home) = xdg_data_home() else {
        return;
    };
    let icon_dir = data_home.join("icons/hicolor/64x64/apps");
    if std::fs::create_dir_all(&icon_dir).is_ok() {
        let icon_png: &[u8] = include_bytes!("../../../assets/crandesk-icon-64.png");
        let _ = std::fs::write(icon_dir.join("crandesk.png"), icon_png);
    }
    let app_dir = data_home.join("applications");
    if std::fs::create_dir_all(&app_dir).is_ok() {
        let entry = render_linux_desktop_entry(&exe, false);
        let _ = std::fs::write(app_dir.join("crandesk.desktop"), entry);
    }
}

#[cfg(target_os = "linux")]
fn set_enabled_linux(enable: bool) -> Result<(), String> {
    let path = linux_autostart_path().ok_or_else(|| "HOME is not set".to_string())?;
    if enable {
        install_linux_launcher_assets();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir autostart: {e}"))?;
        }
        let exe = std::env::current_exe().map_err(|e| format!("resolve executable: {e}"))?;
        let entry = render_linux_desktop_entry(&exe, true);
        std::fs::write(&path, entry).map_err(|e| format!("write autostart entry: {e}"))?;
    } else if path.exists() {
        std::fs::remove_file(&path).map_err(|e| format!("remove autostart entry: {e}"))?;
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(dead_code)]
fn _keep_path_import(_: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn renders_valid_macos_launchagent_and_linux_autostart_entries() {
        let plist = render_macos_plist(
            Path::new("/Applications/CranDesk.app/Contents/MacOS/CranDesk"),
            Path::new("/tmp/crandesk-logs"),
        );
        assert!(plist.contains("<string>dev.crandesk.app</string>"));
        assert!(plist.contains("<string>/Applications/CranDesk.app/Contents/MacOS/CranDesk</string>"));
        assert!(plist.contains("<string>--tray</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));

        let desktop = render_linux_desktop_entry(Path::new("/usr/local/bin/crandesk"), true);
        assert!(desktop.contains("Exec=/usr/local/bin/crandesk --tray"));
        assert!(desktop.contains("Icon=crandesk"));
        assert!(desktop.contains("X-GNOME-Autostart-enabled=true"));

        let launcher = render_linux_desktop_entry(Path::new("/opt/Cran Desk/crandesk"), false);
        assert!(launcher.contains("Exec=\"/opt/Cran Desk/crandesk\""));
        assert!(!launcher.contains("X-GNOME-Autostart-enabled"));
    }
}
