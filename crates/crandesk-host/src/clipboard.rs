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

/// Writes UTF-8 text to the OS clipboard.
pub fn write_clipboard_text(text: &str) {
    #[cfg(target_os = "macos")]
    {
        macos::write_text(text);
    }
    #[cfg(target_os = "linux")]
    {
        linux::write_text(text);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = text;
    }
}

/// Writes PNG image bytes to the OS clipboard.
pub fn write_clipboard_png(png: &[u8]) {
    #[cfg(target_os = "macos")]
    {
        macos::write_png(png);
    }
    #[cfg(target_os = "linux")]
    {
        linux::write_png(png);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = png;
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::ClipboardPayload;
    use std::io::Write;
    use std::process::{Command, Stdio};

    pub fn read() -> Option<ClipboardPayload> {
        // Inspect NSPasteboard type priority so copying text after an image returns text,
        // and copying any macOS image (PNG or TIFF screenshot) returns PNG bytes.
        let out = Command::new("osascript")
            .args([
                "-l",
                "JavaScript",
                "-e",
                r#"
ObjC.import("AppKit");
const pb = $.NSPasteboard.generalPasteboard;
const types = ObjC.unwrap(pb.types);
if (!types) { ""; } else {
  const list = types.map(t => ObjC.unwrap(t));
  let pick = "";
  for (const t of list) {
    if (t === "public.png" || t === "public.tiff" || t === "public.utf8-plain-text") {
      pick = t; break;
    }
  }
  if (pick === "public.png" || pick === "public.tiff") {
    let png = pb.dataForType($.NSPasteboardTypePNG);
    if (!png || png.isNil() || png.length === 0) {
      const tiff = pb.dataForType($.NSPasteboardTypeTIFF);
      if (tiff && !tiff.isNil()) {
        const rep = $.NSBitmapImageRep.imageRepWithData(tiff);
        if (rep && !rep.isNil()) {
          png = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $({}));
        }
      }
    }
    if (png && !png.isNil() && png.length > 0) {
      "PNG:" + ObjC.unwrap(png.base64EncodedStringWithOptions(0));
    } else { ""; }
  } else if (pick === "public.utf8-plain-text") {
    const s = pb.stringForType($.NSPasteboardTypeString);
    (s && !s.isNil()) ? ("TXT:" + ObjC.unwrap(s)) : "";
  } else { ""; }
}
"#,
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout);
        let s = s.trim_end_matches(&['\r', '\n'][..]);
        if let Some(b64) = s.strip_prefix("PNG:") {
            let bytes = decode_b64(b64)?;
            if !bytes.is_empty() {
                return Some(ClipboardPayload::ImagePng(bytes));
            }
        } else if let Some(txt) = s.strip_prefix("TXT:") {
            return Some(ClipboardPayload::Text(txt.to_owned()));
        }
        None
    }

    pub fn write_text(text: &str) {
        if let Ok(mut child) = Command::new("pbcopy").stdin(Stdio::piped()).spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    }

    pub fn write_png(png: &[u8]) {
        let tmp = std::env::temp_dir().join(format!("crandesk-cb-{}.png", crandesk_proto::now_ns()));
        if std::fs::write(&tmp, png).is_err() {
            return;
        }
        let path_s = tmp.to_string_lossy().into_owned();
        let script = r#"
function run(argv) {
  ObjC.import("AppKit");
  const data = $.NSData.dataWithContentsOfFile(argv[0]);
  if (!data || data.isNil()) return;
  const pb = $.NSPasteboard.generalPasteboard;
  pb.clearContents;
  pb.setDataForType(data, $.NSPasteboardTypePNG);
}
"#;
        let _ = Command::new("osascript")
            .args(["-l", "JavaScript", "-e", script, "--", &path_s])
            .status();
        let _ = std::fs::remove_file(&tmp);
    }

    fn decode_b64(input: &str) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(input.len() * 3 / 4);
        let mut buf = 0u32;
        let mut bits = 0u32;
        for b in input.bytes() {
            let val = match b {
                b'A'..=b'Z' => (b - b'A') as u32,
                b'a'..=b'z' => (b - b'a' + 26) as u32,
                b'0'..=b'9' => (b - b'0' + 52) as u32,
                b'+' => 62,
                b'/' => 63,
                b'=' => break,
                b' ' | b'\n' | b'\r' | b'\t' => continue,
                _ => return None,
            };
            buf = (buf << 6) | val;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
            }
        }
        Some(out)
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

    pub fn write_text(text: &str) {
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
                    return;
                }
            }
        }
    }

    pub fn write_png(png: &[u8]) {
        for (cmd, args) in [
            ("wl-copy", &["--type", "image/png"][..]),
            ("xclip", &["-i", "-selection", "clipboard", "-t", "image/png"][..]),
        ] {
            if let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(png);
                }
                if child.wait().is_ok_and(|s| s.success()) {
                    return;
                }
            }
        }
    }
}
