//! macOS clipboard image reading.
//!
//! macOS ships `osascript` and `sips` but not `pngpaste`, so the image path
//! cannot depend on a third-party tool. `pngpaste` is still tried first when
//! installed; otherwise the clipboard is probed with AppleScript and the
//! payload written to a private temp file, converting TIFF to PNG with `sips`.

use std::path::Path;

/// The clipboard flavors eix can read on macOS, in preference order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacClipboardKind {
    Png,
    Tiff,
    Jpeg,
}

impl MacClipboardKind {
    /// AppleScript class name used to coerce the clipboard to this flavor.
    pub fn apple_class(self) -> &'static str {
        match self {
            Self::Png => "«class PNGf»",
            Self::Tiff => "«class TIFF»",
            Self::Jpeg => "«class JPEG»",
        }
    }

    /// File extension that matches the written bytes.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Tiff => "tiff",
            Self::Jpeg => "jpg",
        }
    }
}

/// Pick the flavor to request from `osascript`'s `clipboard info` output
/// (for example `«class PNGf», 1234, «class TIFF», 5678, string, 12`).
///
/// PNG is preferred because it is already the format the daemon accepts;
/// TIFF and JPEG are the other image types macOS places on the clipboard.
pub fn pick_macos_clipboard_kind(clipboard_info: &str) -> Option<MacClipboardKind> {
    for (needle, kind) in [
        ("«class PNGf»", MacClipboardKind::Png),
        ("«class TIFF»", MacClipboardKind::Tiff),
        ("«class JPEG»", MacClipboardKind::Jpeg),
    ] {
        if clipboard_info.contains(needle) {
            return Some(kind);
        }
    }
    None
}

/// AppleScript statements that ask the clipboard for `kind` and write the raw
/// bytes to `target`.
///
/// Uses `«class …»` classes as AppleScript literal text; the `-e` arguments are
/// passed as UTF-8, so `osascript` receives them unchanged.
pub fn macos_clipboard_write_script(kind: MacClipboardKind, target: &Path) -> Vec<String> {
    let path = target
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let class = kind.apple_class();
    vec![
        format!("set the clipboard_data to (the clipboard as {class})"),
        format!(
            "set the file_ref to (open for access POSIX file \"{path}\" with write permission)"
        ),
        "write the clipboard_data to the file_ref".to_string(),
        "close access the file_ref".to_string(),
    ]
}

/// `sips` arguments that convert `source` (TIFF) to a PNG at `target`.
pub fn macos_tiff_to_png_command(source: &Path, target: &Path) -> Vec<String> {
    vec![
        "sips".to_string(),
        "-s".to_string(),
        "format".to_string(),
        "png".to_string(),
        source.to_string_lossy().into_owned(),
        "--out".to_string(),
        target.to_string_lossy().into_owned(),
    ]
}

/// How the macOS read fell back, for tests and the status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacClipboardSource {
    Pngpaste,
    Png,
    Tiff,
    Jpeg,
}

/// The macOS paste chord in a terminal that reports modifier keys (kitty with
/// keyboard enhancement reports Cmd+V as `v` + SUPER instead of a bracketed
/// paste). A bare Cmd+V or Cmd+Shift+V is the paste; any other modifier is a
/// different chord and must not be swallowed.
pub fn is_macos_paste_chord(code: char, super_mod: bool, control_mod: bool, alt_mod: bool) -> bool {
    matches!(code, 'v' | 'V') && super_mod && !control_mod && !alt_mod
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn read_macos_clipboard_image() -> Option<Vec<u8>> {
    let run = |program: &str, args: &[String]| -> Option<Vec<u8>> {
        let output = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        (output.status.success() && !output.stdout.is_empty()).then_some(output.stdout)
    };
    let (bytes, _source) = read_macos_clipboard_image_with(
        |program, args| {
            if program == "pngpaste" {
                run(program, args)
            } else if program == "osascript" {
                let out = std::process::Command::new("osascript")
                    .args(args)
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .output()
                    .ok()?;
                out.status.success().then_some(out.stdout)
            } else {
                run(program, args)
            }
        },
        &std::env::temp_dir(),
    )?;
    Some(bytes)
}

/// Walk the macOS fallback chain with an injected command runner.
///
/// Order: `pngpaste -` (only when installed and it yields bytes), then
/// `osascript` clipboard-info probe, then write PNG / TIFF (via `sips`) / JPEG
/// to unique temp files and read them back. Temp files are removed on every
/// path. `None` when the clipboard holds no image.
pub(crate) fn read_macos_clipboard_image_with(
    mut run: impl FnMut(&str, &[String]) -> Option<Vec<u8>>,
    temp_dir: &Path,
) -> Option<(Vec<u8>, MacClipboardSource)> {
    // 1. A user-installed pngpaste keeps working unchanged.
    if let Some(bytes) = run("pngpaste", &["-".to_string()]) {
        if !bytes.is_empty() {
            return Some((bytes, MacClipboardSource::Pngpaste));
        }
    }
    // 2. Ask AppleScript which image flavors the clipboard carries.
    let info = run(
        "osascript",
        &["-e".to_string(), "clipboard info".to_string()],
    )?;
    let info = String::from_utf8_lossy(&info).into_owned();
    let kind = pick_macos_clipboard_kind(&info)?;
    let stem = format!(
        "eix-clipboard-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let raw = temp_dir.join(format!("{stem}.{}", kind.extension()));
    let target = temp_dir.join(format!("{stem}.png"));
    let mut args = Vec::new();
    for statement in macos_clipboard_write_script(kind, &raw) {
        args.push("-e".to_string());
        args.push(statement);
    }
    let _ = run("osascript", &args);
    let result = if raw.is_file() {
        match kind {
            MacClipboardKind::Png => std::fs::read(&raw)
                .ok()
                .map(|b| (b, MacClipboardSource::Png)),
            MacClipboardKind::Jpeg => std::fs::read(&raw)
                .ok()
                .map(|b| (b, MacClipboardSource::Jpeg)),
            MacClipboardKind::Tiff => {
                let _ = run("sips", &macos_tiff_to_png_command(&raw, &target));
                std::fs::read(&target)
                    .ok()
                    .map(|b| (b, MacClipboardSource::Tiff))
            }
        }
    } else {
        None
    };
    let _ = std::fs::remove_file(&raw);
    let _ = std::fs::remove_file(&target);
    result.filter(|(bytes, _)| !bytes.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_png_tiff_or_jpeg_from_clipboard_info() {
        assert_eq!(
            pick_macos_clipboard_kind("«class PNGf», 1234, «class TIFF», 5678, string, 3"),
            Some(MacClipboardKind::Png)
        );
        assert_eq!(
            pick_macos_clipboard_kind("«class TIFF», 5678, string, 3"),
            Some(MacClipboardKind::Tiff)
        );
        assert_eq!(
            pick_macos_clipboard_kind("«class JPEG», 99, string, 3"),
            Some(MacClipboardKind::Jpeg)
        );
        assert_eq!(pick_macos_clipboard_kind("string, 3, UTF8 text, 5"), None);
        assert_eq!(pick_macos_clipboard_kind(""), None);
    }

    #[test]
    fn apple_script_writes_the_requested_class_to_the_path() {
        let target = Path::new("/tmp/eix-clip.png");
        let script = macos_clipboard_write_script(MacClipboardKind::Png, target);
        assert!(script
            .iter()
            .any(|s| s.contains("the clipboard as «class PNGf»")));
        assert!(script
            .iter()
            .any(|s| s.contains("POSIX file \"/tmp/eix-clip.png\"")));
        assert!(script
            .iter()
            .any(|s| s.contains("write the clipboard_data")));
        assert!(script.iter().any(|s| s.contains("close access")));
    }

    #[test]
    fn sips_converts_tiff_to_png_with_explicit_arguments() {
        assert_eq!(
            macos_tiff_to_png_command(Path::new("/tmp/a.tiff"), Path::new("/tmp/a.png")),
            vec!(
                "sips",
                "-s",
                "format",
                "png",
                "/tmp/a.tiff",
                "--out",
                "/tmp/a.png"
            )
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn pngpaste_wins_when_present() {
        let mut calls: Vec<String> = Vec::new();
        let out = read_macos_clipboard_image_with(
            |program, _args| {
                calls.push(program.to_string());
                (program == "pngpaste").then(|| b"\x89PNG\r\n\x1a\nX".to_vec())
            },
            Path::new("/tmp"),
        );
        assert_eq!(
            out.map(|(bytes, source)| (bytes, source)),
            Some((b"\x89PNG\r\n\x1a\nX".to_vec(), MacClipboardSource::Pngpaste))
        );
        assert_eq!(calls, vec!["pngpaste"]);
    }

    #[test]
    fn falls_back_to_osascript_when_pngpaste_is_missing() {
        let dir = std::env::temp_dir().join(format!("eix-clip-mac-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut calls: Vec<String> = Vec::new();
        let out = read_macos_clipboard_image_with(
            |program, args| {
                calls.push(format!("{program} {}", args.join(" ")));
                if program == "osascript" && args == ["-e", "clipboard info"] {
                    return Some(b"\xc2\xabclass PNGf\xc2\xbb, 100, string, 3".to_vec());
                }
                if program == "osascript" {
                    // Write the PNG bytes the script would have written.
                    if let Some(path) = args.iter().find_map(|a| {
                        a.split("POSIX file \"")
                            .nth(1)
                            .and_then(|s| s.split('"').next())
                    }) {
                        std::fs::write(path, b"\x89PNG\r\n\x1a\nY").unwrap();
                    }
                    return Some(Vec::new());
                }
                None
            },
            &dir,
        );
        assert_eq!(
            out.map(|(bytes, source)| (bytes, source)),
            Some((b"\x89PNG\r\n\x1a\nY".to_vec(), MacClipboardSource::Png))
        );
        assert_eq!(calls[0], "pngpaste -");
        assert_eq!(calls[1], "osascript -e clipboard info");
        assert!(calls[2].starts_with("osascript -e set the clipboard_data"));
        assert!(!calls.iter().any(|c| c.starts_with("sips")));
        // Temp files are cleaned up.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiff_clipboard_is_converted_with_sips() {
        let dir = std::env::temp_dir().join(format!("eix-clip-tiff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut saw_sips = false;
        let out = read_macos_clipboard_image_with(
            |program, args| {
                if program == "osascript" && args.len() == 2 {
                    return Some("«class TIFF», 42, string, 3".as_bytes().to_vec());
                }
                if program == "osascript" {
                    if let Some(path) = args.iter().find_map(|a| {
                        a.split("POSIX file \"")
                            .nth(1)
                            .and_then(|s| s.split('"').next())
                    }) {
                        std::fs::write(path, b"II*\0tiff").unwrap();
                    }
                    return Some(Vec::new());
                }
                if program == "sips" {
                    saw_sips = true;
                    let out_path = args.last().unwrap();
                    std::fs::write(out_path, b"\x89PNG\r\n\x1a\nZ").unwrap();
                    return Some(Vec::new());
                }
                None
            },
            &dir,
        );
        assert!(saw_sips);
        assert_eq!(
            out,
            Some((b"\x89PNG\r\n\x1a\nZ".to_vec(), MacClipboardSource::Tiff))
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_image_on_clipboard_returns_none_without_panicking() {
        let mut calls = 0;
        let out = read_macos_clipboard_image_with(
            |program, args| {
                calls += 1;
                (program == "osascript" && args == ["-e", "clipboard info"])
                    .then(|| "string, 3".as_bytes().to_vec())
            },
            Path::new("/tmp"),
        );
        assert_eq!(out, None);
        assert_eq!(calls, 2, "pngpaste then clipboard info only");
    }

    #[test]
    fn cmd_v_is_a_macos_paste_chord() {
        assert!(is_macos_paste_chord('v', true, false, false));
        assert!(is_macos_paste_chord('V', true, false, false));
        // Ctrl+V is the kitty/Linux chord and never needs SUPER.
        assert!(!is_macos_paste_chord('v', false, true, false));
        // Cmd+Ctrl+V / Cmd+Alt+V are other chords.
        assert!(!is_macos_paste_chord('v', true, true, false));
        assert!(!is_macos_paste_chord('v', true, false, true));
        assert!(!is_macos_paste_chord('c', true, false, false));
        assert!(!is_macos_paste_chord('v', false, false, false));
    }
}
