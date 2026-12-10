//! Bracketed-paste and mouse-report gate for operator input.
//!
//! A terminal may wrap a paste in `ESC[200~` … `ESC[201~` only while the
//! program has asked for it with `ESC[?2004h`, and may send mouse reports only
//! while the program has enabled a mouse-tracking mode (`?9`, `?1000`, `?1001`,
//! `?1002`, `?1003`). The operator's browser terminal decides from a replayed
//! copy of the shell's output, so its idea of those modes can be stale — and
//! any-event hover motion (`(cb & 35) == 35`, e.g. `ESC[<35;86;12M`) floods
//! remote sessions and echoes as `^[[<35;...M` garbage whenever the remote
//! shell or startup prompt is not consuming mouse input.
//!
//! The client sees the real output stream, so it tracks bracketed-paste and
//! mouse modes here:
//! - Paste markers are dropped while `?2004` is off.
//! - Pure hover-motion mouse reports are always dropped.
//! - All other mouse reports (clicks, drags, wheel scroll) are dropped while
//!   no mouse-tracking mode is enabled, and passed through when enabled.

use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
/// The operator console's input frame size (clud.bot `console.ts`).
pub(super) const FRAME: usize = 4096;

const BIT_PASTE: u8 = 1 << 0;
const BIT_MOUSE_X10: u8 = 1 << 1;
const BIT_MOUSE_NORMAL: u8 = 1 << 2;
const BIT_MOUSE_HIGHLIGHT: u8 = 1 << 3;
const BIT_MOUSE_BUTTON: u8 = 1 << 4;
const BIT_MOUSE_ANY: u8 = 1 << 5;
const MOUSE_MASK: u8 =
    BIT_MOUSE_X10 | BIT_MOUSE_NORMAL | BIT_MOUSE_HIGHLIGHT | BIT_MOUSE_BUTTON | BIT_MOUSE_ANY;

const HOVER_MASK: u32 = 35; // 32 (motion) | 3 (no button held)
const MAX_OUTPUT_TAIL: usize = 64;
const MAX_MOUSE_LEN: usize = 32;

/// Active input modes reported by the remote shell; shared by both pumps.
#[derive(Clone, Default)]
pub(super) struct PasteMode(Arc<AtomicU8>);

impl PasteMode {
    pub(super) fn paste_enabled(&self) -> bool {
        (self.0.load(Ordering::Relaxed) & BIT_PASTE) != 0
    }

    pub(super) fn mouse_enabled(&self) -> bool {
        (self.0.load(Ordering::Relaxed) & MOUSE_MASK) != 0
    }

    fn apply(&self, bit: u8, enable: bool) {
        if enable {
            self.0.fetch_or(bit, Ordering::Relaxed);
        } else {
            self.0.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    fn reset(&self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

fn mode_bit(mode: u32) -> Option<u8> {
    match mode {
        2004 => Some(BIT_PASTE),
        9 => Some(BIT_MOUSE_X10),
        1000 => Some(BIT_MOUSE_NORMAL),
        1001 => Some(BIT_MOUSE_HIGHLIGHT),
        1002 => Some(BIT_MOUSE_BUTTON),
        1003 => Some(BIT_MOUSE_ANY),
        _ => None,
    }
}

/// Follows DEC private mode toggles (`ESC[?...h` / `ESC[?...l`) and full
/// resets (`ESC c`) in the shell's output, across chunks.
pub(super) struct OutputTracker {
    mode: PasteMode,
    tail: Vec<u8>,
}

impl OutputTracker {
    pub(super) fn new(mode: PasteMode) -> Self {
        Self {
            mode,
            tail: Vec::new(),
        }
    }

    pub(super) fn observe(&mut self, chunk: &[u8]) {
        let mut seen = std::mem::take(&mut self.tail);
        seen.extend_from_slice(chunk);
        let mut at = 0;
        while at < seen.len() {
            let Some(offset) = seen[at..].iter().position(|&b| b == 0x1b) else {
                break;
            };
            at += offset;
            match scan_output_escape(&seen[at..], &self.mode) {
                OutputScan::Advance(step) => at += step,
                OutputScan::Incomplete => {
                    if seen.len() - at <= MAX_OUTPUT_TAIL {
                        self.tail = seen[at..].to_vec();
                    }
                    break;
                }
            }
        }
    }
}

enum OutputScan {
    Advance(usize),
    Incomplete,
}

fn scan_output_escape(seq: &[u8], mode: &PasteMode) -> OutputScan {
    let Some(&kind) = seq.get(1) else {
        return OutputScan::Incomplete;
    };
    if kind == b'c' {
        mode.reset();
        return OutputScan::Advance(2);
    }
    if kind != b'[' {
        return OutputScan::Advance(1);
    }
    let Some(&prefix) = seq.get(2) else {
        return OutputScan::Incomplete;
    };
    if prefix != b'?' {
        return OutputScan::Advance(2);
    }
    let mut end = 3;
    while end < seq.len() && (seq[end].is_ascii_digit() || seq[end] == b';') {
        end += 1;
    }
    let Some(&fin) = seq.get(end) else {
        return OutputScan::Incomplete;
    };
    if matches!(fin, b'h' | b'l') {
        apply_private_modes(&seq[3..end], fin == b'h', mode);
    }
    OutputScan::Advance(end + 1)
}

fn apply_private_modes(params: &[u8], enable: bool, mode: &PasteMode) {
    for part in params.split(|&b| b == b';') {
        if let Some(bit) = std::str::from_utf8(part)
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .and_then(mode_bit)
        {
            mode.apply(bit, enable);
        }
    }
}

/// Removes stale paste markers and unwanted mouse reports from operator input.
/// The console splits long input into frames of [`FRAME`] bytes; a sequence cut
/// by such a split is held until the next frame completes it. A shorter frame
/// is never held, so a lone Esc keypress is delivered at once.
pub(super) struct InputFilter {
    mode: PasteMode,
    pending: Vec<u8>,
}

impl InputFilter {
    pub(super) fn new(mode: PasteMode) -> Self {
        Self {
            mode,
            pending: Vec::new(),
        }
    }

    pub(super) fn filter(&mut self, data: &[u8]) -> Vec<u8> {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(data);
        let paste_enabled = self.mode.paste_enabled();
        let mouse_enabled = self.mode.mouse_enabled();
        let allow_hold = data.len() == FRAME;

        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != 0x1b {
                let next_esc = bytes[i..]
                    .iter()
                    .position(|&b| b == 0x1b)
                    .unwrap_or(bytes.len() - i);
                out.extend_from_slice(&bytes[i..i + next_esc]);
                i += next_esc;
                continue;
            }
            let rest = &bytes[i..];
            if !paste_enabled {
                if rest.starts_with(PASTE_START) || rest.starts_with(PASTE_END) {
                    i += PASTE_START.len();
                    continue;
                }
                if allow_hold && rest.len() < PASTE_START.len() && is_marker_prefix(rest) {
                    self.pending = rest.to_vec();
                    break;
                }
            }
            match match_mouse_report(rest) {
                MouseMatch::Complete { len, is_hover } => {
                    if !is_hover && mouse_enabled {
                        out.extend_from_slice(&rest[..len]);
                    }
                    i += len;
                    continue;
                }
                MouseMatch::Incomplete if allow_hold && rest.len() <= MAX_MOUSE_LEN => {
                    self.pending = rest.to_vec();
                    break;
                }
                MouseMatch::Incomplete | MouseMatch::None => {}
            }
            out.push(0x1b);
            i += 1;
        }
        out
    }
}

enum MouseMatch {
    Complete { len: usize, is_hover: bool },
    Incomplete,
    None,
}

fn is_hover_code(code: u32) -> bool {
    (code & HOVER_MASK) == HOVER_MASK
}

fn match_mouse_report(rest: &[u8]) -> MouseMatch {
    let Some(&second) = rest.get(1) else {
        return MouseMatch::Incomplete;
    };
    if second != b'[' {
        return MouseMatch::None;
    }
    let Some(&third) = rest.get(2) else {
        return MouseMatch::Incomplete;
    };
    match third {
        b'<' => parse_sgr_mouse(rest),
        b'M' => parse_x10_mouse(rest),
        b'0'..=b'9' => parse_urxvt_mouse(rest),
        _ => MouseMatch::None,
    }
}

fn parse_sgr_mouse(rest: &[u8]) -> MouseMatch {
    match parse_three_numbers(&rest[3..], |fin| matches!(fin, b'M' | b'm')) {
        NumParse::Complete { cb, consumed } => MouseMatch::Complete {
            len: 3 + consumed,
            is_hover: is_hover_code(cb),
        },
        NumParse::Incomplete => MouseMatch::Incomplete,
        NumParse::Invalid => MouseMatch::None,
    }
}

fn parse_urxvt_mouse(rest: &[u8]) -> MouseMatch {
    match parse_three_numbers(&rest[2..], |fin| fin == b'M') {
        NumParse::Complete { cb, consumed } => MouseMatch::Complete {
            len: 2 + consumed,
            is_hover: cb.checked_sub(32).is_some_and(is_hover_code),
        },
        NumParse::Incomplete => MouseMatch::Incomplete,
        NumParse::Invalid => MouseMatch::None,
    }
}

fn parse_x10_mouse(rest: &[u8]) -> MouseMatch {
    if rest.len() < 6 {
        return MouseMatch::Incomplete;
    }
    let is_hover = u32::from(rest[3])
        .checked_sub(32)
        .is_some_and(is_hover_code);
    MouseMatch::Complete { len: 6, is_hover }
}

enum NumParse {
    Complete { cb: u32, consumed: usize },
    Incomplete,
    Invalid,
}

/// Parses `<cb>;<x>;<y><final>` starting after `ESC[<` (SGR) or `ESC[` (urxvt).
fn parse_three_numbers(slice: &[u8], is_final: impl Fn(u8) -> bool) -> NumParse {
    let mut i = 0;
    let mut field = 0u8;
    let mut digits = 0usize;
    let mut cb = 0u32;
    while i < slice.len() {
        let b = slice[i];
        if b.is_ascii_digit() {
            if digits >= 6 {
                return NumParse::Invalid;
            }
            if field == 0 {
                cb = cb.saturating_mul(10).saturating_add(u32::from(b - b'0'));
            }
            digits += 1;
            i += 1;
        } else if b == b';' {
            if digits == 0 || field >= 2 {
                return NumParse::Invalid;
            }
            field += 1;
            digits = 0;
            i += 1;
        } else if is_final(b) && field == 2 && digits > 0 {
            return NumParse::Complete {
                cb,
                consumed: i + 1,
            };
        } else {
            return NumParse::Invalid;
        }
    }
    NumParse::Incomplete
}

fn is_marker_prefix(bytes: &[u8]) -> bool {
    PASTE_START.starts_with(bytes) || PASTE_END.starts_with(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (OutputTracker, InputFilter) {
        let mode = PasteMode::default();
        (OutputTracker::new(mode.clone()), InputFilter::new(mode))
    }

    const PASTE: &[u8] = b"\x1b[200~curl -fsSL https://clud.bot/install.sh | sh\x1b[201~";
    const CLEAN: &[u8] = b"curl -fsSL https://clud.bot/install.sh | sh";

    #[test]
    fn markers_are_dropped_before_the_shell_enables_bracketed_paste() {
        let (_, mut input) = pair();
        assert_eq!(input.filter(PASTE), CLEAN);
    }

    #[test]
    fn markers_pass_through_while_the_shell_enabled_bracketed_paste() {
        let (mut output, mut input) = pair();
        output.observe(b"\x1b[?2004h[user@host ~]$ ");
        assert_eq!(input.filter(PASTE), PASTE);
    }

    #[test]
    fn markers_are_dropped_after_the_shell_disables_it_to_run_a_command() {
        let (mut output, mut input) = pair();
        output.observe(b"\x1b[?2004h$ ");
        output.observe(b"sudo systemctl stop tailscaled\r\n\x1b[?2004l\r");
        assert_eq!(input.filter(PASTE), CLEAN);
    }

    #[test]
    fn the_last_mode_change_in_a_chunk_wins() {
        let (mut output, mut input) = pair();
        output.observe(b"\x1b[?2004l\r\nout\r\n\x1b[?2004h$ ");
        assert_eq!(input.filter(PASTE), PASTE);
        output.observe(b"\x1b[?2004h$ \x1b[?2004l");
        assert_eq!(input.filter(PASTE), CLEAN);
    }

    #[test]
    fn a_mode_change_split_across_output_chunks_is_seen() {
        let (mut output, mut input) = pair();
        output.observe(b"prompt \x1b[?20");
        output.observe(b"04h$ ");
        assert_eq!(input.filter(PASTE), PASTE);
        output.observe(b"\x1b[?2004");
        output.observe(b"l");
        assert_eq!(input.filter(PASTE), CLEAN);
    }

    #[test]
    fn a_marker_split_across_full_input_frames_is_still_dropped() {
        let (_, mut input) = pair();
        let mut paste = b"\x1b[200~".to_vec();
        paste.extend(std::iter::repeat_n(b'a', 2 * FRAME));
        paste.extend_from_slice(b"\x1b[201~");
        let mut got = Vec::new();
        // Cut so that both markers straddle a frame boundary.
        let mut shifted = vec![b'a'; FRAME - 3];
        shifted.extend_from_slice(&paste);
        for frame in shifted.chunks(FRAME) {
            got.extend(input.filter(frame));
        }
        assert_eq!(got.len(), FRAME - 3 + 2 * FRAME);
        assert!(got.iter().all(|b| *b == b'a'));
    }

    #[test]
    fn a_lone_escape_keypress_is_delivered_immediately() {
        let (_, mut input) = pair();
        assert_eq!(input.filter(b"\x1b"), b"\x1b");
        assert_eq!(input.filter(b"\x1b["), b"\x1b[");
    }

    #[test]
    fn other_escape_sequences_are_untouched() {
        let (_, mut input) = pair();
        let keys = b"\x1b[A\x1b[B\x1b[1;5C\x1bOP\x03\r";
        assert_eq!(input.filter(keys), keys);
        assert_eq!(input.filter(b"\x1b[2~x"), b"\x1b[2~x");
    }

    #[test]
    fn sgr_hover_motion_spam_is_always_dropped_even_when_mouse_mode_is_active() {
        let (mut output, mut input) = pair();
        let hover_spam =
            b"\x1b[<35;86;12M\x1b[<35;87;12M\x1b[<35;88;12M\x1b[<39;91;12M\x1b[<51;58;2m";
        // Before mouse tracking is enabled.
        assert_eq!(input.filter(hover_spam), b"");
        // Even after a TUI enables ?1003h / ?1000;1006h and ?2004h.
        output.observe(b"\x1b[?1000;1003;1006;2004h");
        assert_eq!(input.filter(hover_spam), b"");
        let mixed = b"y\x1b[<35;86;12M\r";
        assert_eq!(input.filter(mixed), b"y\r");
    }

    #[test]
    fn clicks_drags_and_wheel_scroll_require_active_mouse_mode() {
        let (mut output, mut input) = pair();
        let click = b"\x1b[<0;12;5M\x1b[<0;12;5m";
        let drag = b"\x1b[<32;12;5M";
        let wheel = b"\x1b[<64;12;5M\x1b[<65;12;5M";
        // Dropped while shell has not enabled mouse tracking.
        assert_eq!(input.filter(click), b"");
        assert_eq!(input.filter(drag), b"");
        assert_eq!(input.filter(wheel), b"");
        // Passed through once TUI enables ?1000;1006h.
        output.observe(b"\x1b[?1000;1006h");
        assert_eq!(input.filter(click), click);
        assert_eq!(input.filter(drag), drag);
        assert_eq!(input.filter(wheel), wheel);
        // Dropped again after TUI disables mouse tracking or full reset (ESC c).
        output.observe(b"\x1b[?1000l");
        assert_eq!(input.filter(click), b"");
        output.observe(b"\x1b[?1002h");
        assert_eq!(input.filter(click), click);
        output.observe(b"\x1bc");
        assert_eq!(input.filter(click), b"");
    }

    #[test]
    fn urxvt_and_x10_hover_reports_use_offset_32_and_keep_releases_when_enabled() {
        let (mut output, mut input) = pair();
        output.observe(b"\x1b[?1000h");
        // urxvt hover = 32 + 35 = 67; urxvt release = 32 + 3 = 35 (must keep!).
        assert_eq!(input.filter(b"\x1b[67;86;12M"), b"");
        assert_eq!(input.filter(b"\x1b[35;86;12M"), b"\x1b[35;86;12M");
        // X10 hover = 32 + 35 = 67 ('C'); X10 left press = 32 + 0 = 32 (' ').
        assert_eq!(input.filter(b"\x1b[MC!!"), b"");
        assert_eq!(input.filter(b"\x1b[M !!"), b"\x1b[M !!");
    }

    #[test]
    fn sgr_hover_report_split_across_full_input_frames_is_still_dropped() {
        let (_, mut input) = pair();
        let mut shifted = vec![b'a'; FRAME - 5];
        shifted.extend_from_slice(b"\x1b[<35;86;12Mb");
        let mut got = Vec::new();
        for frame in shifted.chunks(FRAME) {
            got.extend(input.filter(frame));
        }
        assert_eq!(got.len(), FRAME - 5 + 1);
        assert_eq!(got.last(), Some(&b'b'));
    }
}
