//! Clipboard paste helpers for PTY-mode Ctrl+V interception (#328).

use std::borrow::Cow;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Matches the 50 MiB upper bound checked by the WezTerm paste action.
const MAX_KITTY_PASTE_BYTES: usize = 50 * 1024 * 1024;

/// What the clipboard held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KittyPasteKind {
    Text,
    Image,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct KittyPastePayload {
    pub kind: KittyPasteKind,
    pub value: String,
    pub bytes: usize,
}

/// Take one clipboard snapshot for the native WezTerm paste helper. Images
/// have priority over text when the clipboard advertises both formats.
pub fn kitty_clipboard_payload() -> io::Result<KittyPastePayload> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|err| io::Error::other(format!("open clipboard: {err}")))?;
    if let Ok(image) = clipboard.get_image() {
        let dir = kitty_pictures_dir()?;
        return kitty_image_payload_in(&dir, image.width, image.height, image.bytes.as_ref());
    }
    let text = clipboard
        .get_text()
        .map_err(|err| io::Error::other(format!("read clipboard text or image: {err}")))?;
    kitty_text_payload(text)
}

/// Print one clipboard snapshot as a single JSON line on `stdout` for the
/// `clud-kittyterm-paste` helper; failures go to `stderr` only. Returns the
/// process exit code.
pub fn write_kitty_paste(
    read: io::Result<KittyPastePayload>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    match read {
        Ok(payload) => {
            let json = match serde_json::to_string(&payload) {
                Ok(json) => json,
                Err(error) => {
                    let _ = writeln!(stderr, "clipboard JSON failed: {error}");
                    return 1;
                }
            };
            if writeln!(stdout, "{json}").is_err() {
                let _ = writeln!(stderr, "clipboard output failed");
                return 1;
            }
            0
        }
        Err(error) => {
            let _ = writeln!(stderr, "clipboard snapshot failed: {error}");
            1
        }
    }
}

fn kitty_text_payload(text: String) -> io::Result<KittyPastePayload> {
    let bytes = text.len();
    if bytes == 0 || bytes > MAX_KITTY_PASTE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "clipboard text is empty or exceeds 50 MiB",
        ));
    }
    Ok(KittyPastePayload {
        kind: KittyPasteKind::Text,
        value: text,
        bytes,
    })
}

fn kitty_pictures_dir() -> io::Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = kernal_api::platform::fs::user_picture_dir() {
        candidates.push(path.join("clud-kitty-pastes"));
    }
    if let Some(path) = crate::home::user_home() {
        let fallback = path.join("Pictures").join("clud-kitty-pastes");
        if !candidates.contains(&fallback) {
            candidates.push(fallback);
        }
    }
    for path in candidates {
        if std::fs::create_dir_all(&path).is_ok() && path.is_dir() {
            return Ok(path);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no writable user Pictures directory for Kitty clipboard image",
    ))
}

fn kitty_image_payload_in(
    dir: &Path,
    width: usize,
    height: usize,
    rgba: &[u8],
) -> io::Result<KittyPastePayload> {
    let byte_count = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "clipboard dimensions overflow")
        })?;
    if byte_count != rgba.len() || byte_count > MAX_KITTY_PASTE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "clipboard image byte count is invalid or exceeds 50 MiB",
        ));
    }
    let width = u32::try_from(width)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "clipboard image too wide"))?;
    let height = u32::try_from(height)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "clipboard image too tall"))?;
    let image = image::RgbaImage::from_raw(width, height, rgba.to_vec()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "clipboard image byte count is invalid",
        )
    })?;

    // The temporary file is private until complete. `persist_noclobber` then
    // publishes the PNG at a random create-new path without overwriting one.
    let mut temporary = kernal_api::platform::fs::TemporaryFile::in_directory(dir, ".tmp")?;
    image::DynamicImage::ImageRgba8(image)
        .write_to(temporary.as_file_mut(), image::ImageFormat::Png)
        .map_err(|err| io::Error::other(format!("encode clipboard png: {err}")))?;
    temporary.as_file_mut().sync_all()?;
    let bytes = usize::try_from(temporary.as_file().metadata()?.len())
        .map_err(|_| io::Error::other("clipboard PNG size overflow"))?;
    if bytes == 0 || bytes > MAX_KITTY_PASTE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "clipboard PNG is empty or exceeds 50 MiB",
        ));
    }
    let mut random = [0_u8; 16];
    kernal_api::random::SecureRandom::fill(&mut random)
        .map_err(|err| io::Error::other(format!("name clipboard PNG: {err}")))?;
    let suffix = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let path = dir.join(format!("paste-{suffix}.png"));
    let value = path
        .to_str()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard PNG path is not UTF-8",
            )
        })?
        .to_string();
    temporary
        .persist_noclobber(&path)
        .map_err(|err| io::Error::other(format!("publish clipboard PNG: {err}")))?;
    Ok(KittyPastePayload {
        kind: KittyPasteKind::Image,
        value,
        bytes,
    })
}

/// How a saved clipboard image path is encoded for the child PTY.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClipboardPasteFormat {
    /// Legacy raw path followed by `\n` (Claude Code / Codex).
    #[default]
    RawPathWithNewline,
    /// Bracketed paste (`\x1b[200~...\x1b[201~`) without a trailing newline,
    /// double-quoting paths containing whitespace so Antigravity CLI (`agy`)
    /// attaches the image as media rather than typing it as text or opening
    /// the `/` slash-command popup.
    BracketedPath,
}

/// Which Ctrl+V encodings should be intercepted for clipboard-image expansion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CtrlVExpandOptions {
    /// Expand legacy raw `0x16` (Ctrl+V) bytes.
    pub legacy_byte: bool,
    /// Expand Kitty keyboard-protocol CSI-u Ctrl+V press/repeat sequences
    /// (e.g. `\x1b[118;5u`, `\x1b[118;5:1u`, `\x1b[118:86;5u`, `\x1b[118;5:2u`).
    /// Key-release events (`:3`) are never expanded.
    pub kitty_csi_u: bool,
}

pub fn handle_clipboard() -> io::Result<Option<Vec<u8>>> {
    handle_clipboard_with_format(ClipboardPasteFormat::RawPathWithNewline)
}

pub fn handle_clipboard_with_format(format: ClipboardPasteFormat) -> io::Result<Option<Vec<u8>>> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|err| io::Error::other(format!("open clipboard: {err}")))?;
    let image = match clipboard.get_image() {
        Ok(image) => image,
        Err(_) => return Ok(None),
    };
    let path = write_clipboard_png(image.width, image.height, image.bytes.as_ref())?;
    Ok(Some(path_to_pty_bytes_with_format(&path, format)))
}

pub fn expand_ctrl_v_bytes<F>(chunk: &[u8], handle_clipboard: F) -> Cow<'_, [u8]>
where
    F: FnMut() -> Option<Vec<u8>>,
{
    expand_ctrl_v_bytes_with_options(
        chunk,
        CtrlVExpandOptions {
            legacy_byte: true,
            kitty_csi_u: false,
        },
        handle_clipboard,
    )
}

pub fn expand_ctrl_v_bytes_with_options<F>(
    chunk: &[u8],
    options: CtrlVExpandOptions,
    mut handle_clipboard: F,
) -> Cow<'_, [u8]>
where
    F: FnMut() -> Option<Vec<u8>>,
{
    let maybe_legacy = options.legacy_byte && chunk.contains(&CTRL_V);
    let maybe_kitty = options.kitty_csi_u && chunk.contains(&0x1b);
    if !maybe_legacy && !maybe_kitty {
        return Cow::Borrowed(chunk);
    }

    let mut out = Vec::with_capacity(chunk.len());
    let mut i = 0;
    while i < chunk.len() {
        if let Some(end) = bracketed_paste_span_end(chunk, i) {
            out.extend_from_slice(&chunk[i..end]);
            i = end;
            continue;
        }
        if options.legacy_byte && chunk[i] == CTRL_V {
            if let Some(bytes) = handle_clipboard() {
                out.extend_from_slice(&bytes);
            } else {
                out.push(CTRL_V);
            }
            i += 1;
            continue;
        }
        if options.kitty_csi_u {
            if let Some(end) = kitty_ctrl_v_span_end(chunk, i) {
                if let Some(bytes) = handle_clipboard() {
                    out.extend_from_slice(&bytes);
                } else {
                    out.extend_from_slice(&chunk[i..end]);
                }
                i = end;
                continue;
            }
        }
        out.push(chunk[i]);
        i += 1;
    }
    Cow::Owned(out)
}

fn bracketed_paste_span_end(chunk: &[u8], start: usize) -> Option<usize> {
    if !chunk[start..].starts_with(PASTE_START) {
        return None;
    }
    let body_start = start + PASTE_START.len();
    let rel_end = chunk[body_start..]
        .windows(PASTE_END.len())
        .position(|window| window == PASTE_END)?;
    Some(body_start + rel_end + PASTE_END.len())
}

fn kitty_ctrl_v_span_end(chunk: &[u8], start: usize) -> Option<usize> {
    let params = chunk[start..].strip_prefix(b"\x1b[")?;
    let rel_end = params
        .iter()
        .position(|&byte| matches!(byte, 0x40..=0x7e))?;
    let matched = match params[rel_end] {
        b'u' => csi_u_params_are_ctrl_v(&params[..rel_end]),
        b'~' => modify_other_keys_params_are_ctrl_v(&params[..rel_end]),
        _ => false,
    };
    if !matched {
        return None;
    }
    Some(start + 2 + rel_end + 1)
}

fn modifier_is_plain_ctrl(encoded: u32) -> bool {
    const SHIFT_BIT: u32 = 1;
    const ALT_BIT: u32 = 2;
    const CTRL_BIT: u32 = 4;
    const SUPER_BIT: u32 = 8;
    const HYPER_BIT: u32 = 16;
    const META_BIT: u32 = 32;
    const FORBIDDEN_MODS: u32 = SHIFT_BIT | ALT_BIT | SUPER_BIT | HYPER_BIT | META_BIT;

    let Some(modifiers) = encoded.checked_sub(1) else {
        return false;
    };
    (modifiers & CTRL_BIT) != 0 && (modifiers & FORBIDDEN_MODS) == 0
}

/// Decide whether a Kitty CSI-u parameter payload (e.g. `118;5`, `118;5:1`,
/// `118:86;5`, `118;133`) is a Ctrl+V press or repeat (never release `:3`).
fn csi_u_params_are_ctrl_v(params: &[u8]) -> bool {
    const EVENT_RELEASE: u32 = 3;

    let Ok(payload) = std::str::from_utf8(params) else {
        return false;
    };
    let mut fields = payload.split(';');
    let Some(key_field) = fields.next() else {
        return false;
    };
    let mut key_parts = key_field.split(':');
    let key = key_parts.next().and_then(|code| code.parse::<u32>().ok());
    let _shifted = key_parts.next();
    let base = key_parts.next().and_then(|code| code.parse::<u32>().ok());
    if !matches!(key, Some(118) | Some(86)) && base != Some(118) {
        return false;
    }

    let Some(modifier_field) = fields.next() else {
        return false;
    };
    let mut modifier_parts = modifier_field.split(':');
    let Some(encoded_modifiers) = modifier_parts
        .next()
        .and_then(|value| value.parse::<u32>().ok())
    else {
        return false;
    };
    if !modifier_is_plain_ctrl(encoded_modifiers) {
        return false;
    }

    let event_type = modifier_parts
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(1);
    event_type != EVENT_RELEASE
}

/// Decide whether an xterm `modifyOtherKeys` CSI parameter payload
/// (`27;<modifier>;<codepoint>~`, e.g. `27;5;118` or `27;5;86`) is Ctrl+V.
fn modify_other_keys_params_are_ctrl_v(params: &[u8]) -> bool {
    let Ok(payload) = std::str::from_utf8(params) else {
        return false;
    };
    let mut fields = payload.split(';');
    let first = fields.next().and_then(|value| value.parse::<u32>().ok());
    let modifier = fields.next().and_then(|value| value.parse::<u32>().ok());
    let key = fields.next().and_then(|value| value.parse::<u32>().ok());
    first == Some(27)
        && modifier.is_some_and(modifier_is_plain_ctrl)
        && matches!(key, Some(118) | Some(86))
        && fields.next().is_none()
}

pub fn write_clipboard_png(width: usize, height: usize, rgba: &[u8]) -> io::Result<PathBuf> {
    let width_u32 = u32::try_from(width)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "clipboard image too wide"))?;
    let height_u32 = u32::try_from(height)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "clipboard image too tall"))?;
    let image =
        image::RgbaImage::from_raw(width_u32, height_u32, rgba.to_vec()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "clipboard image byte count does not match dimensions",
            )
        })?;
    let dir = std::env::temp_dir().join("clud-clipboard");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(unique_png_name());
    image
        .save_with_format(&path, image::ImageFormat::Png)
        .map_err(|err| io::Error::other(format!("write clipboard png: {err}")))?;
    Ok(path)
}

/// Encode a single filesystem path as a bracketed paste block without a
/// trailing newline, double-quoting paths that contain whitespace so TUIs
/// like Antigravity CLI (`agy`) attach them as a single media path.
pub fn format_path_for_bracketed_paste(path: &str) -> Vec<u8> {
    let needs_quotes = path.chars().any(char::is_whitespace);
    let mut bytes = Vec::with_capacity(
        PASTE_START.len() + path.len() + PASTE_END.len() + if needs_quotes { 2 } else { 0 },
    );
    bytes.extend_from_slice(PASTE_START);
    if needs_quotes {
        bytes.push(b'"');
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(b'"');
    } else {
        bytes.extend_from_slice(path.as_bytes());
    }
    bytes.extend_from_slice(PASTE_END);
    bytes
}

pub fn path_to_pty_bytes_with_format(path: &Path, format: ClipboardPasteFormat) -> Vec<u8> {
    match format {
        ClipboardPasteFormat::RawPathWithNewline => path_to_pty_bytes(path),
        ClipboardPasteFormat::BracketedPath => {
            format_path_for_bracketed_paste(&path.to_string_lossy())
        }
    }
}

fn path_to_pty_bytes(path: &Path) -> Vec<u8> {
    let mut bytes = path.to_string_lossy().into_owned().into_bytes();
    bytes.push(b'\n');
    bytes
}

fn unique_png_name() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("paste-{}-{nanos}.png", std::process::id())
}

const CTRL_V: u8 = 0x16;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_ctrl_v_replaces_marker_when_clipboard_has_bytes() {
        let expanded = expand_ctrl_v_bytes(b"a\x16b", || Some(b"image.png\n".to_vec()));
        assert_eq!(expanded.as_ref(), b"aimage.png\nb");
    }

    #[test]
    fn expand_ctrl_v_falls_through_when_clipboard_unavailable() {
        let expanded = expand_ctrl_v_bytes(b"a\x16b", || None);
        assert_eq!(expanded.as_ref(), b"a\x16b");
    }

    #[test]
    fn expand_ctrl_v_borrows_chunks_without_marker() {
        let expanded = expand_ctrl_v_bytes(b"abc", || Some(b"unused".to_vec()));
        assert!(matches!(expanded, Cow::Borrowed(_)));
        assert_eq!(expanded.as_ref(), b"abc");
    }

    #[test]
    fn format_path_for_bracketed_paste_quotes_only_paths_with_whitespace() {
        assert_eq!(
            format_path_for_bracketed_paste("/tmp/clud-clipboard/paste-1.png"),
            b"\x1b[200~/tmp/clud-clipboard/paste-1.png\x1b[201~"
        );
        assert_eq!(
            format_path_for_bracketed_paste(r"C:\Users\My Name\AppData\Local\Temp\paste-1.png"),
            b"\x1b[200~\"C:\\Users\\My Name\\AppData\\Local\\Temp\\paste-1.png\"\x1b[201~"
        );
        assert!(
            !format_path_for_bracketed_paste("/tmp/a.png").contains(&b'\n'),
            "bracketed paste path must not include a trailing newline"
        );
    }

    #[test]
    fn path_to_pty_bytes_with_format_switches_between_raw_and_bracketed() {
        let path = Path::new("/tmp/clud-clipboard/paste-1.png");
        assert_eq!(
            path_to_pty_bytes_with_format(path, ClipboardPasteFormat::RawPathWithNewline),
            b"/tmp/clud-clipboard/paste-1.png\n"
        );
        assert_eq!(
            path_to_pty_bytes_with_format(path, ClipboardPasteFormat::BracketedPath),
            b"\x1b[200~/tmp/clud-clipboard/paste-1.png\x1b[201~"
        );
    }

    #[test]
    fn expand_ctrl_v_with_kitty_expands_press_and_repeat_variants() {
        let opts = CtrlVExpandOptions {
            legacy_byte: true,
            kitty_csi_u: true,
        };
        let replacement = b"\x1b[200~/tmp/paste.png\x1b[201~";
        for seq in [
            b"\x16".as_slice(),
            b"\x1b[118;5u",
            b"\x1b[118;5:1u",
            b"\x1b[118;5:2u",
            b"\x1b[118:86;5u",
            b"\x1b[118::118;5u",
            b"\x1b[1084::118;5u",
            b"\x1b[86;69u",
            b"\x1b[118;133u",
            b"\x1b[27;5;118~",
            b"\x1b[27;5;86~",
        ] {
            let mut input = b"pre".to_vec();
            input.extend_from_slice(seq);
            input.extend_from_slice(b"post");
            let expanded =
                expand_ctrl_v_bytes_with_options(&input, opts, || Some(replacement.to_vec()));
            let mut expected = b"pre".to_vec();
            expected.extend_from_slice(replacement);
            expected.extend_from_slice(b"post");
            assert_eq!(expanded.as_ref(), expected.as_slice(), "seq {seq:?}");
        }
    }

    #[test]
    fn expand_ctrl_v_with_kitty_ignores_release_other_modifiers_and_non_v_keys() {
        let opts = CtrlVExpandOptions {
            legacy_byte: true,
            kitty_csi_u: true,
        };
        for seq in [
            b"\x1b[118;5:3u".as_slice(), // release
            b"\x1b[118;6u",              // Ctrl+Shift+V
            b"\x1b[86;6u",               // Ctrl+Shift+V
            b"\x1b[118;7u",              // Ctrl+Alt+V
            b"\x1b[118;13u",             // Ctrl+Super+V
            b"\x1b[118u",                // bare v
            b"\x1b[118;1u",              // unmodified v
            b"\x1b[99;5u",               // Ctrl+C
            b"\x1b[118;0u",              // invalid modifier 0
            b"\x1b[27;6;118~",           // modifyOtherKeys Ctrl+Shift+V
            b"\x1b[27;5;99~",            // modifyOtherKeys Ctrl+C
        ] {
            let mut reads = 0;
            let expanded = expand_ctrl_v_bytes_with_options(seq, opts, || {
                reads += 1;
                Some(b"should-not-paste".to_vec())
            });
            assert_eq!(expanded.as_ref(), seq, "seq {seq:?}");
            assert_eq!(reads, 0, "clipboard must not be read for {seq:?}");
        }
    }

    #[test]
    fn expand_ctrl_v_with_kitty_falls_through_when_clipboard_has_no_image() {
        let opts = CtrlVExpandOptions {
            legacy_byte: true,
            kitty_csi_u: true,
        };
        let expanded = expand_ctrl_v_bytes_with_options(b"a\x1b[118;5ub", opts, || None);
        assert_eq!(expanded.as_ref(), b"a\x1b[118;5ub");
    }

    #[test]
    fn expand_ctrl_v_never_mutates_literal_bytes_inside_bracketed_paste() {
        let opts = CtrlVExpandOptions {
            legacy_byte: true,
            kitty_csi_u: true,
        };
        let chunk = b"\x1b[200~literal \x16 and \x1b[118;5u\x1b[201~";
        let mut reads = 0;
        let expanded = expand_ctrl_v_bytes_with_options(chunk, opts, || {
            reads += 1;
            Some(b"unexpected".to_vec())
        });
        assert_eq!(expanded.as_ref(), chunk);
        assert_eq!(reads, 0);
    }

    #[test]
    fn write_clipboard_png_rejects_bad_rgba_len() {
        let err = write_clipboard_png(2, 2, &[0, 0, 0]).expect_err("bad len");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn kitty_text_payload_counts_utf8_bytes_and_rejects_empty_or_oversized_text() {
        let payload = kitty_text_payload("hello 🦀".to_string()).unwrap();
        assert_eq!(payload.kind, KittyPasteKind::Text);
        assert_eq!(payload.value, "hello 🦀");
        assert_eq!(payload.bytes, "hello 🦀".len());
        assert!(kitty_text_payload(String::new()).is_err());
        assert!(kitty_text_payload("x".repeat(MAX_KITTY_PASTE_BYTES + 1)).is_err());
    }

    #[test]
    fn kitty_image_payload_writes_distinct_complete_png_files() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let rgba = [255, 0, 0, 255];
        let first = kitty_image_payload_in(dir.path(), 1, 1, &rgba).unwrap();
        let second = kitty_image_payload_in(dir.path(), 1, 1, &rgba).unwrap();
        assert_eq!(first.kind, KittyPasteKind::Image);
        assert_ne!(first.value, second.value);
        assert_eq!(
            first.bytes as u64,
            std::fs::metadata(&first.value).unwrap().len()
        );
        assert!(image::open(&first.value).is_ok());
        assert!(image::open(&second.value).is_ok());
    }

    #[test]
    fn kitty_image_payload_rejects_bad_dimensions_without_leaving_files() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let error = kitty_image_payload_in(dir.path(), usize::MAX, 2, &[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn emits_one_json_object_for_text_without_logs_on_stdout() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = write_kitty_paste(
            Ok(KittyPastePayload {
                kind: KittyPasteKind::Text,
                value: "hello 🦀".into(),
                bytes: "hello 🦀".len(),
            }),
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        let payload: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(payload["kind"], "text");
        assert_eq!(payload["value"], "hello 🦀");
        assert_eq!(payload["bytes"], "hello 🦀".len());
        assert_eq!(stdout.iter().filter(|&&byte| byte == b'\n').count(), 1);
    }

    #[test]
    fn emits_image_path_and_file_size_in_json() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = write_kitty_paste(
            Ok(KittyPastePayload {
                kind: KittyPasteKind::Image,
                value: "C:/Users/test/Pictures/clud-kitty-pastes/paste-1.png".into(),
                bytes: 1234,
            }),
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        let payload: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(payload["kind"], "image");
        assert_eq!(payload["bytes"], 1234);
        assert_eq!(
            payload["value"],
            "C:/Users/test/Pictures/clud-kitty-pastes/paste-1.png"
        );
    }

    #[test]
    fn failure_returns_nonzero_without_stdout_json() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = write_kitty_paste(
            Err(io::Error::new(io::ErrorKind::NotFound, "empty clipboard")),
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(code, 1);
        assert!(stdout.is_empty());
        assert!(String::from_utf8(stderr)
            .unwrap()
            .contains("empty clipboard"));
    }
}
