//! Terminal query responder: programs inside panes probe their "terminal"
//! (DA1/DA2, cursor position, OSC color queries, kitty protocol checks) and
//! hang or warn when nothing answers — the host's emulator only parses output,
//! it never replies. This module scans a pane's output chunk for the common
//! queries and produces the byte responses to write back into the PTY, as the
//! terminal thegn impersonates would.
//!
//! Pure (bytes in → bytes out) and unit-tested; the event loop calls it right
//! after feeding pane output.

/// The pane's foreground/background, as OSC 10/11 must report them. Passed in
/// rather than read from the palette global so this module stays pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneColors {
    pub fg: (u8, u8, u8),
    pub bg: (u8, u8, u8),
}

/// Maximum retained body of one incomplete terminal control sequence. The
/// parser continues discarding an oversized sequence through its terminator,
/// so its suffix can never be mistaken for a top-level query.
pub(crate) const MAX_QUERY_CONTROL: usize = 4096;

#[derive(Debug, Default)]
enum StreamState {
    #[default]
    Text,
    Escape,
    Csi,
    Osc {
        escape: bool,
    },
    Apc {
        escape: bool,
    },
    DiscardCsi,
    DiscardOsc {
        escape: bool,
    },
    DiscardApc {
        escape: bool,
    },
}

/// Per-pane incremental query scanner. Its bounded sequence retention follows
/// the same lifecycle and discard-through-terminator contract as the OSC 52
/// clipboard stream parser, while keeping query matching and clipboard
/// admission separate (queries answer immediately; consented clipboard sets
/// may remain pending under writer backpressure). Reset it only through
/// `pty_drain::reset_terminal_streams`, which also resets the clipboard
/// parser; register any third streaming parser there.
#[derive(Debug, Default)]
pub(crate) struct QueryParser {
    state: StreamState,
    body: Vec<u8>,
    keyboard: KeyboardOptIn,
    synchronized_keyboard: Option<KeyboardOptIn>,
    origin: OriginMode,
}

/// DECOM origin mode and the DECSTBM scroll-region top it is relative to.
/// The emulator keeps its scroll region private, so the scanner mirrors the
/// two pieces of state a cursor position report needs, following the same
/// rules as the alacritty grid: DECSTBM with `top >= bottom` is ignored, a
/// resize or RIS resets the region to the full screen, and RIS clears DECOM.
#[derive(Debug, Default)]
struct OriginMode {
    enabled: bool,
    /// 0-based first row of the scroll region.
    region_top: u16,
    /// Screen rows when the region was set; a different size means the
    /// emulator has since resized and reset its region to the full screen.
    region_rows: u16,
    /// Last grid size observed by the scanner. Track both dimensions because
    /// Alacritty resets DECSTBM on width-only resizes too.
    observed_size: Option<(u16, u16)>,
}

impl OriginMode {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn update_csi(&mut self, body: &[u8], size: (u16, u16)) {
        match body.split_last() {
            Some((b'r', params)) => self.update_region(params, size.0),
            Some((b'h', params)) => self.update_private_modes(params, true, size.0),
            Some((b'l', params)) => self.update_private_modes(params, false, size.0),
            _ => {}
        }
    }

    fn observe_size(&mut self, size: (u16, u16)) {
        if self.observed_size.is_some_and(|observed| observed != size) {
            self.region_top = 0;
            self.region_rows = size.0;
        }
        self.observed_size = Some(size);
    }

    fn update_region(&mut self, params: &[u8], rows: u16) {
        let mut fields = params.split(|byte| *byte == b';');
        let Some(top) = fields.next().and_then(|top| parse_optional_decimal(top, 1)) else {
            return;
        };
        let bottom = match fields.next() {
            None => u32::from(rows),
            Some(bottom) => match parse_optional_decimal(bottom, 0) {
                Some(0) => u32::from(rows),
                Some(bottom) => bottom,
                None => return,
            },
        };
        if fields.next().is_some() {
            return;
        }
        let top = top.max(1);
        if top >= bottom {
            return;
        }
        self.region_top = (top - 1).min(u32::from(rows)) as u16;
        self.region_rows = rows;
    }

    fn update_private_modes(&mut self, params: &[u8], enabled: bool, rows: u16) {
        let Some(params) = params.strip_prefix(b"?") else {
            return;
        };
        for mode in params.split(|byte| *byte == b';') {
            match parse_decimal(mode) {
                // Alacritty's DECCOLM handler resets DECSTBM without
                // changing the grid size or DECOM state.
                Some(3) => {
                    self.region_top = 0;
                    self.region_rows = rows;
                }
                Some(6) => self.enabled = enabled,
                _ => {}
            }
        }
    }

    /// The cursor as CPR must report it: relative to the scroll-region top
    /// while DECOM is set.
    fn report_cursor(&self, cursor: (u16, u16), rows: u16) -> (u16, u16) {
        if !self.enabled || self.region_rows != rows {
            return cursor;
        }
        (cursor.0.saturating_sub(self.region_top), cursor.1)
    }
}

/// Keyboard modes requested by one pane. Kitty's stack is intentionally
/// bounded: a misbehaving child cannot make the host retain unbounded state.
#[derive(Debug, Clone, Default)]
struct KeyboardOptIn {
    modify_other_keys: u8,
    base: u8,
    kitty: [u8; 8],
    kitty_len: u8,
}

impl KeyboardOptIn {
    fn reset(&mut self) {
        self.modify_other_keys = 0;
        self.base = 0;
        self.kitty = [0; 8];
        self.kitty_len = 0;
    }

    fn extended_keys(&self) -> bool {
        self.modify_other_keys >= 1 || self.current_kitty_flags() & 1 != 0
    }

    fn current_kitty_flags(&self) -> u8 {
        if self.kitty_len == 0 {
            self.base
        } else {
            self.kitty[usize::from(self.kitty_len - 1)]
        }
    }

    fn update_csi(&mut self, body: &[u8]) {
        match body.last() {
            Some(b'm') => self.update_modify_other_keys(body),
            Some(b'u') => self.update_kitty(body),
            _ => {}
        }
    }

    fn update_modify_other_keys(&mut self, body: &[u8]) {
        let Some(params) = body.strip_suffix(b"m") else {
            return;
        };
        let Some(value) = params.strip_prefix(b">4") else {
            return;
        };
        let level = match value {
            b"" | b";" => Some(0),
            [b';', rest @ ..] => parse_decimal(rest).map(|level| level.min(3) as u8),
            _ => None,
        };
        if let Some(level) = level {
            self.modify_other_keys = level;
        }
    }

    fn update_kitty(&mut self, body: &[u8]) {
        let Some(params) = body.strip_suffix(b"u") else {
            return;
        };
        if let Some(flags) = params.strip_prefix(b">") {
            if let Some(flags) = parse_optional_decimal(flags, 0) {
                let flags = (flags & 0x1f) as u8;
                if self.kitty_len == self.kitty.len() as u8 {
                    self.kitty.copy_within(1.., 0);
                    self.kitty_len -= 1;
                }
                self.kitty[usize::from(self.kitty_len)] = flags;
                self.kitty_len += 1;
            }
            return;
        }
        if let Some(count) = params.strip_prefix(b"<") {
            if let Some(count) = parse_optional_decimal(count, 1) {
                self.kitty_len = self.kitty_len.saturating_sub(count.min(8) as u8);
            }
            return;
        }
        if let Some(params) = params.strip_prefix(b"=") {
            let (flags, mode) = match params.iter().position(|byte| *byte == b';') {
                Some(index) => (&params[..index], &params[index + 1..]),
                None => (params, &[][..]),
            };
            let Some(flags) = parse_decimal(flags) else {
                return;
            };
            let Some(mode) = parse_optional_decimal(mode, 1) else {
                return;
            };
            let flags = (flags & 0x1f) as u8;
            let current = self.current_kitty_flags();
            let updated = match mode {
                1 => Some(flags),
                2 => Some(current | flags),
                3 => Some(current & !flags),
                _ => None,
            };
            match updated {
                Some(updated) if self.kitty_len == 0 => self.base = updated,
                Some(updated) => {
                    self.kitty[usize::from(self.kitty_len - 1)] = updated;
                }
                None => {}
            }
        }
    }
}

fn parse_optional_decimal(value: &[u8], default: u32) -> Option<u32> {
    if value.is_empty() {
        Some(default)
    } else {
        parse_decimal(value)
    }
}

fn parse_decimal(value: &[u8]) -> Option<u32> {
    if value.is_empty() {
        return None;
    }
    value.iter().try_fold(0_u32, |number, byte| {
        if !byte.is_ascii_digit() {
            return None;
        }
        number.checked_mul(10)?.checked_add(u32::from(*byte - b'0'))
    })
}

impl QueryParser {
    pub(crate) fn reset(&mut self) {
        self.state = StreamState::Text;
        self.body.clear();
        self.keyboard.reset();
        self.synchronized_keyboard = None;
        self.origin.reset();
    }

    pub(crate) fn extended_keys(&self) -> bool {
        self.keyboard.extended_keys()
    }

    /// The exact xterm modifyOtherKeys level requested by this pane.
    pub(crate) fn modify_other_keys_level(&self) -> u8 {
        self.keyboard.modify_other_keys
    }

    /// Track streaming terminal modes without producing terminal query replies.
    /// The daemon snapshot path uses this parser state but has no PTY reply path.
    pub(crate) fn track_modes(&mut self, bytes: &[u8]) {
        drop(self.feed_inner(
            bytes,
            (0, 0),
            (0, 0),
            PaneColors {
                fg: (0, 0, 0),
                bg: (0, 0, 0),
            },
            false,
        ));
    }

    pub(crate) fn feed(
        &mut self,
        bytes: &[u8],
        cursor: (u16, u16),
        size: (u16, u16),
        colors: PaneColors,
    ) -> Vec<u8> {
        self.feed_inner(bytes, cursor, size, colors, true)
    }

    fn feed_inner(
        &mut self,
        bytes: &[u8],
        cursor: (u16, u16),
        size: (u16, u16),
        colors: PaneColors,
        answer_queries: bool,
    ) -> Vec<u8> {
        self.origin.observe_size(size);
        let mut out = Vec::new();
        for &byte in bytes {
            let state = std::mem::take(&mut self.state);
            self.state = match state {
                StreamState::Text => {
                    if byte == 0x1b {
                        StreamState::Escape
                    } else {
                        StreamState::Text
                    }
                }
                StreamState::Escape => match byte {
                    b'[' => {
                        self.body.clear();
                        StreamState::Csi
                    }
                    b']' => {
                        self.body.clear();
                        StreamState::Osc { escape: false }
                    }
                    b'_' => {
                        self.body.clear();
                        StreamState::Apc { escape: false }
                    }
                    b'P' | b'^' | b'X' => StreamState::DiscardApc { escape: false },
                    0x1b => StreamState::Escape,
                    b'c' => {
                        self.keyboard.reset();
                        self.synchronized_keyboard = None;
                        self.origin.reset();
                        StreamState::Text
                    }
                    _ => StreamState::Text,
                },
                StreamState::Csi => {
                    if (0x40..=0x7e).contains(&byte) {
                        if self.body.len() < MAX_QUERY_CONTROL {
                            self.body.push(byte);
                            match self.body.as_slice() {
                                b"?2026h" => {
                                    if self.synchronized_keyboard.is_none() {
                                        self.synchronized_keyboard = Some(self.keyboard.clone());
                                    }
                                }
                                b"?2026l" => {
                                    if let Some(keyboard) = self.synchronized_keyboard.take() {
                                        self.keyboard = keyboard;
                                    }
                                }
                                _ => {
                                    if let Some(keyboard) = &mut self.synchronized_keyboard {
                                        keyboard.update_csi(&self.body);
                                    } else {
                                        self.keyboard.update_csi(&self.body);
                                    }
                                }
                            }
                            self.origin.update_csi(&self.body, size);
                            if answer_queries {
                                let cursor = self.origin.report_cursor(cursor, size.0);
                                respond_csi(&self.body, cursor, size, &mut out);
                            }
                        }
                        self.body.clear();
                        StreamState::Text
                    } else if byte == 0x1b {
                        self.body.clear();
                        StreamState::Escape
                    } else if self.body.len() == MAX_QUERY_CONTROL {
                        self.body.clear();
                        StreamState::DiscardCsi
                    } else {
                        self.body.push(byte);
                        StreamState::Csi
                    }
                }
                StreamState::Osc { escape } => {
                    let ended = byte == 7 || escape && byte == b'\\';
                    if self.body.len() == MAX_QUERY_CONTROL {
                        self.body.clear();
                        if ended {
                            StreamState::Text
                        } else {
                            StreamState::DiscardOsc {
                                escape: byte == 0x1b,
                            }
                        }
                    } else {
                        self.body.push(byte);
                        if ended {
                            let end = self.body.len() - if byte == 7 { 1 } else { 2 };
                            if answer_queries {
                                respond_osc(&self.body[..end], colors, &mut out);
                            }
                            self.body.clear();
                            StreamState::Text
                        } else if byte.is_ascii_control() && byte != 0x1b {
                            self.body.clear();
                            StreamState::DiscardOsc { escape: false }
                        } else {
                            StreamState::Osc {
                                escape: byte == 0x1b,
                            }
                        }
                    }
                }
                StreamState::Apc { escape } => {
                    let ended = escape && byte == b'\\';
                    if self.body.len() == MAX_QUERY_CONTROL {
                        self.body.clear();
                        if ended {
                            StreamState::Text
                        } else {
                            StreamState::DiscardApc {
                                escape: byte == 0x1b,
                            }
                        }
                    } else {
                        self.body.push(byte);
                        if ended {
                            let end = self.body.len() - 2;
                            if answer_queries {
                                respond_apc(&self.body[..end], &mut out);
                            }
                            self.body.clear();
                            StreamState::Text
                        } else {
                            StreamState::Apc {
                                escape: byte == 0x1b,
                            }
                        }
                    }
                }
                StreamState::DiscardCsi => {
                    if byte == 0x1b {
                        self.body.clear();
                        StreamState::Escape
                    } else if (0x40..=0x7e).contains(&byte) {
                        StreamState::Text
                    } else {
                        StreamState::DiscardCsi
                    }
                }
                StreamState::DiscardOsc { escape } => {
                    if byte == 7 || escape && byte == b'\\' {
                        StreamState::Text
                    } else {
                        StreamState::DiscardOsc {
                            escape: byte == 0x1b,
                        }
                    }
                }
                StreamState::DiscardApc { escape } => {
                    if escape && byte == b'\\' {
                        StreamState::Text
                    } else {
                        StreamState::DiscardApc {
                            escape: byte == 0x1b,
                        }
                    }
                }
            };
        }
        out
    }
}

// The legacy whole-buffer `query_responses` and its `csi_seq` / `osc_seq` /
// `find_st` slicing helpers lived here. `QueryParser::feed` replaces them: a
// one-shot scan of a single buffer cannot recognise a sequence split across
// fairness slices, which is the defect this change fixes. They survived only
// as test helpers, so the tests now drive `feed` and assert the live path.

fn respond_csi(seq: &[u8], cursor: (u16, u16), size: (u16, u16), out: &mut Vec<u8>) {
    match seq {
        // DA1: "what are you?" — a VT220-class color terminal.
        b"c" | b"0c" => out.extend_from_slice(b"\x1b[?62;4;6;22c"),
        // DA2: secondary attributes (type;version;rom).
        b">c" | b">0c" => out.extend_from_slice(b"\x1b[>1;10;0c"),
        // DSR 5: status report — OK.
        b"5n" => out.extend_from_slice(b"\x1b[0n"),
        // DSR 6: cursor position report (1-based).
        b"6n" => {
            let _ = std::io::Write::write_fmt(
                // best-effort: infallible: writing into a Vec<u8> cannot fail
                out,
                format_args!("\x1b[{};{}R", cursor.0 + 1, cursor.1 + 1),
            );
        }
        // Kitty keyboard protocol query: no flags pushed inside panes.
        b"?u" => out.extend_from_slice(b"\x1b[?0u"),
        // XTVERSION.
        b">q" | b">0q" => {
            let _ = std::io::Write::write_fmt(
                // best-effort: infallible: writing into a Vec<u8> cannot fail
                out,
                format_args!("\x1bP>|thegn {}\x1b\\", env!("CARGO_PKG_VERSION")),
            );
        }
        // XTWINOPS 18: text-area size in cells.
        b"18t" => {
            let _ = std::io::Write::write_fmt(out, format_args!("\x1b[8;{};{}t", size.0, size.1)); // best-effort: infallible: writing into a Vec<u8> cannot fail
        }
        // XTWINOPS 14: text-area size in pixels (approximate cell metrics —
        // image-preview probes only need a plausible ratio).
        b"14t" => {
            let _ = std::io::Write::write_fmt(
                // best-effort: infallible: writing into a Vec<u8> cannot fail
                out,
                format_args!("\x1b[4;{};{}t", (size.0 as u32) * 16, (size.1 as u32) * 8),
            );
        }
        _ => {}
    }
}

fn respond_osc(seq: &[u8], colors: PaneColors, out: &mut Vec<u8>) {
    // OSC 10/11 color queries: report the pane's text / background colors so
    // apps that theme against the terminal blend with the palette.
    //
    // These used to be the hardcoded `theme::TEXT` / `theme::BG0` — the
    // *legacy* pre-prism constants (`#14161f`), which are not the live
    // palette's `bg0` (`#0b0e16`) and were not what the compositor painted
    // either. Three different answers to "what colour is this pane". The
    // caller now passes the same tokens `compositor::default_pair` resolves
    // with, so what we advertise is what we draw.
    let rgb = |(r, g, b): (u8, u8, u8)| -> String {
        format!("rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}")
    };
    if seq == b"10;?" {
        let _ = std::io::Write::write_fmt(out, format_args!("\x1b]10;{}\x1b\\", rgb(colors.fg))); // best-effort: infallible: writing into a Vec<u8> cannot fail
    } else if seq == b"11;?" {
        let _ = std::io::Write::write_fmt(out, format_args!("\x1b]11;{}\x1b\\", rgb(colors.bg))); // best-effort: infallible: writing into a Vec<u8> cannot fail
    }
}

fn respond_apc(body: &[u8], out: &mut Vec<u8>) {
    // Kitty graphics probe (`a=q`): reply with an error for the probed image
    // id so clients conclude "no graphics support" instead of timing out.
    if body.first() != Some(&b'G') || !body.windows(3).any(|w| w == b"a=q") {
        return;
    }
    // `q=2` asks for no error replies, and this reply is always an error: a
    // client that suppressed it would otherwise see it land as stray input.
    if kitty_quiet(body) >= 2 {
        return;
    }
    let id: String = body
        .windows(2)
        .position(|w| w == b"i=")
        .map(|p| {
            body[p + 2..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .map(|&b| b as char)
                .collect()
        })
        .unwrap_or_default();
    if id.is_empty() {
        out.extend_from_slice(b"\x1b_GENOTSUPPORTED:\x1b\\");
    } else {
        let _ = std::io::Write::write_fmt(out, format_args!("\x1b_Gi={id};ENOTSUPPORTED:\x1b\\")); // best-effort: infallible: writing into a Vec<u8> cannot fail
    }
}

/// The kitty graphics `q=` quiet level from the control keys (before `;`),
/// 0 when absent or malformed. The last well-formed occurrence wins.
fn kitty_quiet(body: &[u8]) -> u32 {
    let control = body[1..].split(|byte| *byte == b';').next().unwrap_or(&[]);
    control
        .split(|byte| *byte == b',')
        .filter_map(|field| field.strip_prefix(b"q="))
        .filter_map(parse_decimal)
        .next_back()
        .unwrap_or(0)
}

#[path = "osc_clipboard.rs"]
pub(crate) mod clipboard;

#[cfg(test)]
fn osc_passthrough(bytes: &[u8]) -> Vec<u8> {
    let mut parser = clipboard::Clipboard::default();
    parser.feed(bytes, true);
    let mut out = Vec::new();
    parser.submit(|bytes| {
        out = bytes;
        Ok(())
    });
    out
}

// The drawer→host control channel (`OSC 5379`) grammar moved to
// `thegn_core::file_manager` — it is the file-manager seam's control
// vocabulary, decoded only for providers whose caps declare a control channel.

#[cfg(test)]
mod tests {
    use super::*;

    const COLORS: PaneColors = PaneColors {
        fg: (237, 240, 248),
        bg: (11, 14, 22),
    };

    fn resp(bytes: &[u8]) -> Vec<u8> {
        QueryParser::default().feed(bytes, (4, 9), (24, 80), COLORS)
    }

    #[test]
    fn da_and_dsr_queries_get_answers() {
        assert_eq!(resp(b"\x1b[c"), b"\x1b[?62;4;6;22c");
        assert_eq!(resp(b"\x1b[>c"), b"\x1b[>1;10;0c");
        assert_eq!(resp(b"\x1b[5n"), b"\x1b[0n");
        // CPR is 1-based.
        assert_eq!(resp(b"\x1b[6n"), b"\x1b[5;10R");
        assert_eq!(resp(b"\x1b[?u"), b"\x1b[?0u");
    }

    #[test]
    fn window_size_reports_cells_and_pixels() {
        assert_eq!(resp(b"\x1b[18t"), b"\x1b[8;24;80t");
        assert_eq!(resp(b"\x1b[14t"), b"\x1b[4;384;640t");
    }

    #[test]
    fn osc_color_queries_report_the_callers_pane_colors() {
        // Not a hardcoded constant: the answer must be the pair the compositor
        // actually paints, or a pane's apps theme against a background nothing
        // draws. `rgb:` doubles each byte to the 16-bit-per-channel form.
        let bg = String::from_utf8(resp(b"\x1b]11;?\x07")).unwrap();
        assert_eq!(bg, "\x1b]11;rgb:0b0b/0e0e/1616\x1b\\", "{bg:?}");
        let fg = String::from_utf8(resp(b"\x1b]10;?\x1b\\")).unwrap();
        assert_eq!(fg, "\x1b]10;rgb:eded/f0f0/f8f8\x1b\\", "{fg:?}");
    }

    #[test]
    fn osc_color_queries_follow_a_recoloured_palette() {
        let themed = PaneColors {
            fg: (1, 2, 3),
            bg: (4, 5, 6),
        };
        let out = QueryParser::default().feed(b"\x1b]11;?\x07", (0, 0), (24, 80), themed);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b]11;rgb:0404/0505/0606\x1b\\"
        );
    }

    #[test]
    fn kitty_graphics_probe_gets_an_error_reply() {
        let r = resp(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
        let s = String::from_utf8(r).unwrap();
        assert!(s.contains("i=31;ENOTSUPPORTED"), "{s:?}");
    }

    #[test]
    fn kitty_graphics_probe_honours_quiet_error_suppression() {
        // q=2 suppresses error replies; the probe reply is always an error.
        assert!(resp(b"\x1b_Gi=31,a=q,q=2\x1b\\").is_empty());
        assert!(resp(b"\x1b_Gq=2,i=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\").is_empty());
        // q=1 only suppresses OK replies, q=0 suppresses nothing.
        for query in [
            b"\x1b_Gi=31,a=q,q=1\x1b\\".as_slice(),
            b"\x1b_Gi=31,a=q,q=0\x1b\\".as_slice(),
        ] {
            assert_eq!(resp(query), b"\x1b_Gi=31;ENOTSUPPORTED:\x1b\\", "{query:?}");
        }
        // A `q=2` lookalike in the payload is not a control key.
        assert_eq!(
            resp(b"\x1b_Gi=31,a=q;q=2\x1b\\"),
            b"\x1b_Gi=31;ENOTSUPPORTED:\x1b\\"
        );
    }

    #[test]
    fn cursor_report_is_relative_to_the_scroll_region_under_decom() {
        let mut parser = QueryParser::default();
        let size = (24, 80);
        // Region rows 5..=20 (1-based), origin mode on, cursor on absolute
        // 0-based row 6 → origin-relative row 2 → reported 1-based row 3.
        assert!(
            parser
                .feed(b"\x1b[5;20r\x1b[?6h", (0, 0), size, COLORS)
                .is_empty()
        );
        assert_eq!(parser.feed(b"\x1b[6n", (6, 9), size, COLORS), b"\x1b[3;10R");
        // DECRST 6 (here among other modes) restores absolute reports.
        assert!(parser.feed(b"\x1b[?1;6l", (0, 0), size, COLORS).is_empty());
        assert_eq!(parser.feed(b"\x1b[6n", (6, 9), size, COLORS), b"\x1b[7;10R");
        // The region persists while DECOM is off and applies once it is set.
        assert!(parser.feed(b"\x1b[?6h", (0, 0), size, COLORS).is_empty());
        assert_eq!(parser.feed(b"\x1b[6n", (6, 9), size, COLORS), b"\x1b[3;10R");
        // An invalid region (top >= bottom) is ignored, as the emulator does.
        assert!(parser.feed(b"\x1b[9;9r", (0, 0), size, COLORS).is_empty());
        assert_eq!(parser.feed(b"\x1b[6n", (6, 9), size, COLORS), b"\x1b[3;10R");
        // A resize resets the emulator's region to the full screen.
        assert_eq!(
            parser.feed(b"\x1b[6n", (6, 9), (30, 80), COLORS),
            b"\x1b[7;10R"
        );
        // DECSTBM with defaults resets to the full screen too.
        assert!(
            parser
                .feed(b"\x1b[5;20r\x1b[r", (0, 0), size, COLORS)
                .is_empty()
        );
        assert_eq!(parser.feed(b"\x1b[6n", (6, 9), size, COLORS), b"\x1b[7;10R");
        // RIS clears origin mode and the region.
        assert!(
            parser
                .feed(b"\x1b[5;20r\x1bc", (0, 0), size, COLORS)
                .is_empty()
        );
        assert_eq!(parser.feed(b"\x1b[6n", (6, 9), size, COLORS), b"\x1b[7;10R");
    }

    #[test]
    fn cursor_report_matches_the_emulator_cursor_under_decom() {
        use crate::emulator::PaneEmulator;
        // Drive the real emulator and the scanner with the same stream: CUP
        // under DECOM is region-relative, so CPR must echo the CUP row back.
        let mut emu = crate::emulator::AlacrittyEmulator::new(24, 80, 0);
        let mut parser = QueryParser::default();
        let stream = b"\x1b[5;20r\x1b[?6h\x1b[3;10H";
        emu.advance(stream);
        assert!(
            parser
                .feed(stream, emu.cursor(), emu.size(), COLORS)
                .is_empty()
        );
        assert_eq!(emu.cursor(), (6, 9), "CUP 3 lands on absolute row 7");
        assert_eq!(
            parser.feed(b"\x1b[6n", emu.cursor(), emu.size(), COLORS),
            b"\x1b[3;10R"
        );
    }

    #[test]
    fn cursor_report_tracks_width_and_height_resets_with_the_emulator() {
        use crate::emulator::PaneEmulator;

        let mut emu = crate::emulator::AlacrittyEmulator::new(24, 80, 0);
        let mut parser = QueryParser::default();
        let region = b"\x1b[5;20r\x1b[?6h";
        emu.advance(region);
        assert!(
            parser
                .feed(region, emu.cursor(), emu.size(), COLORS)
                .is_empty()
        );

        // Alacritty resets DECSTBM on a width-only resize but leaves DECOM on.
        emu.resize(24, 100);
        emu.advance(b"\x1b[7;10H");
        assert!(
            parser
                .feed(b"", emu.cursor(), emu.size(), COLORS)
                .is_empty()
        );
        assert_eq!(emu.cursor(), (6, 9));
        assert_eq!(
            parser.feed(b"\x1b[6n", emu.cursor(), emu.size(), COLORS),
            b"\x1b[7;10R"
        );

        // Start a separate region for the height change. Observing the
        // intermediate size must prevent the old 24-row offset from returning.
        let mut emu = crate::emulator::AlacrittyEmulator::new(24, 80, 0);
        let mut parser = QueryParser::default();
        emu.advance(region);
        assert!(
            parser
                .feed(region, emu.cursor(), emu.size(), COLORS)
                .is_empty()
        );
        let cup = b"\x1b[3;10H";
        emu.advance(cup);
        assert!(
            parser
                .feed(cup, emu.cursor(), emu.size(), COLORS)
                .is_empty()
        );
        assert_eq!(emu.cursor(), (6, 9));
        emu.resize(30, 100);
        assert_eq!(
            parser.feed(b"\x1b[6n", emu.cursor(), emu.size(), COLORS),
            b"\x1b[7;10R"
        );
        emu.resize(24, 100);
        assert_eq!(
            parser.feed(b"\x1b[6n", emu.cursor(), emu.size(), COLORS),
            b"\x1b[7;10R"
        );
    }

    #[test]
    fn cursor_report_tracks_deccolm_scroll_region_resets_in_mode_order() {
        use crate::emulator::PaneEmulator;

        for deccolm in [b"\x1b[?3h".as_slice(), b"\x1b[?3l".as_slice()] {
            let mut emu = crate::emulator::AlacrittyEmulator::new(24, 80, 0);
            let mut parser = QueryParser::default();
            let setup = b"\x1b[5;20r\x1b[?6h";
            emu.advance(setup);
            assert!(
                parser
                    .feed(setup, emu.cursor(), emu.size(), COLORS)
                    .is_empty()
            );
            emu.advance(deccolm);
            assert!(
                parser
                    .feed(deccolm, emu.cursor(), emu.size(), COLORS)
                    .is_empty()
            );
            let cup = b"\x1b[7;10H";
            emu.advance(cup);
            assert!(
                parser
                    .feed(cup, emu.cursor(), emu.size(), COLORS)
                    .is_empty()
            );
            assert_eq!(emu.cursor(), (6, 9));
            assert_eq!(
                parser.feed(b"\x1b[6n", emu.cursor(), emu.size(), COLORS),
                b"\x1b[7;10R"
            );
        }
    }

    #[test]
    fn osc52_clipboard_sets_forward_verbatim() {
        let seq = b"before\x1b]52;c;aGVsbG8=\x07after";
        let fwd = osc_passthrough(seq);
        assert_eq!(fwd, b"\x1b]52;c;aGVsbG8=\x07");
        assert!(
            osc_passthrough(b"\x1b]11;?\x07").is_empty(),
            "queries are not clipboard sets"
        );
        // ST-terminated form too.
        let st = b"\x1b]52;c;eA==\x1b\\";
        assert_eq!(osc_passthrough(st), st);
    }

    // The drawer control-channel decode moved to `thegn_core::file_manager`
    // (the seam owns its grammar); its tests live there.

    #[test]
    fn ordinary_output_produces_no_responses() {
        assert!(resp(b"hello \x1b[31mred\x1b[0m world\r\n").is_empty());
        // A DA-looking final byte inside ordinary SGR must not trigger.
        assert!(resp(b"\x1b[1;31m").is_empty());
        // Multiple queries in one chunk all answer.
        let r = resp(b"\x1b[c\x1b[6n");
        assert!(r.starts_with(b"\x1b[?62"));
        assert!(r.ends_with(b"\x1b[5;10R"));
    }

    #[test]
    fn every_supported_query_survives_every_two_slice_boundary_once() {
        let queries: &[&[u8]] = &[
            b"\x1b[c",
            b"\x1b[0c",
            b"\x1b[>c",
            b"\x1b[>0c",
            b"\x1b[5n",
            b"\x1b[6n",
            b"\x1b[?u",
            b"\x1b[>q",
            b"\x1b[>0q",
            b"\x1b[18t",
            b"\x1b[14t",
            b"\x1b]10;?\x07",
            b"\x1b]11;?\x07",
            b"\x1b]10;?\x1b\\",
            b"\x1b]11;?\x1b\\",
            b"\x1b_Gi=31,s=1,a=q\x1b\\",
            b"\x1b_Ga=q\x1b\\",
        ];
        for query in queries {
            let expected = resp(query);
            assert!(!expected.is_empty(), "fixture has no reply: {query:?}");
            for split in 0..=query.len() {
                let mut parser = QueryParser::default();
                let mut actual = parser.feed(&query[..split], (4, 9), (24, 80), COLORS);
                actual.extend(parser.feed(&query[split..], (4, 9), (24, 80), COLORS));
                assert_eq!(actual, expected, "split {split} of {query:?}");
            }
        }
    }

    #[test]
    fn oversized_controls_discard_through_their_semantic_terminator() {
        let valid = b"\x1b[5n";
        let cases: &[(&[u8], &[u8])] =
            &[(b"\x1b[", b"n"), (b"\x1b]", b"\x07"), (b"\x1b_", b"\x1b\\")];
        for (prefix, terminator) in cases {
            let mut oversized = prefix.to_vec();
            oversized.extend(std::iter::repeat_n(b'x', MAX_QUERY_CONTROL + 20));
            oversized.extend_from_slice(terminator);
            let mut parser = QueryParser::default();
            let mut out = parser.feed(&oversized, (4, 9), (24, 80), COLORS);
            assert!(parser.body.len() <= MAX_QUERY_CONTROL);
            assert!(parser.body.capacity() <= MAX_QUERY_CONTROL);
            out.extend(parser.feed(valid, (4, 9), (24, 80), COLORS));
            assert_eq!(out, b"\x1b[0n");
        }
    }

    #[test]
    fn parser_reset_and_pane_isolation_prevent_cross_stream_completion() {
        let mut a = QueryParser::default();
        let mut b = QueryParser::default();
        assert!(a.feed(b"\x1b[", (4, 9), (24, 80), COLORS).is_empty());
        assert!(b.feed(b"5n", (4, 9), (24, 80), COLORS).is_empty());
        a.reset();
        assert!(a.feed(b"5n", (4, 9), (24, 80), COLORS).is_empty());
        assert_eq!(a.feed(b"\x1b[5n", (4, 9), (24, 80), COLORS), b"\x1b[0n");
        assert!(
            b.feed(b"5n", (0, 0), (24, 80), COLORS).is_empty(),
            "pane b cannot complete pane a's partial CSI"
        );
    }

    #[test]
    fn queries_inside_osc_apc_and_other_strings_are_not_top_level() {
        for input in [
            b"\x1b]x\x1b[5n\x07".as_slice(),
            b"\x1b_Gx\x1b[5n\x1b\\".as_slice(),
            b"\x1bPx\x1b[5n\x1b\\".as_slice(),
        ] {
            let mut parser = QueryParser::default();
            assert!(parser.feed(input, (4, 9), (24, 80), COLORS).is_empty());
        }
    }

    #[test]
    fn hostile_query_reply_sequences_are_not_written_back() {
        for input in [
            b"\x1bP$qm\x1b\\".as_slice(), // DECRQSS
            b"\x1b[?6n".as_slice(),       // private cursor report
            b"\x1b[?c".as_slice(),        // private device attributes
            b"\x1b]8;;javascript:alert(1)\x07".as_slice(),
            b"\x1b]8;;file:///etc/passwd\x07".as_slice(),
        ] {
            let mut parser = QueryParser::default();
            assert!(
                parser.feed(input, (4, 9), (24, 80), COLORS).is_empty(),
                "unexpected PTY reply for {input:?}"
            );
        }
    }

    #[test]
    fn hostile_pane_output_corpus_is_filtered_and_bounded() {
        let mut clipboard = super::clipboard::Clipboard::default();
        clipboard.feed(b"\x1b]52;c;U0VDUkVU\x07", false);
        assert!(
            !clipboard.has_pending(),
            "pane writes are denied by default"
        );

        let colors = PaneColors {
            fg: (237, 240, 248),
            bg: (11, 14, 22),
        };
        let mut queries = QueryParser::default();
        for hostile in [
            b"\x1bP$qm\x1b\\".as_slice(),
            b"\x1b[?6n".as_slice(),
            b"\x1b[?c".as_slice(),
            b"\x1b]8;;javascript:alert(1)\x07".as_slice(),
            b"\x1b]8;;file:///etc/passwd\x07".as_slice(),
        ] {
            assert!(
                queries.feed(hostile, (4, 9), (24, 80), colors).is_empty(),
                "hostile sequence must not generate PTY input: {hostile:?}"
            );
        }
    }

    fn feed_mode(parser: &mut QueryParser, mode: &[u8]) -> Vec<u8> {
        parser.feed(mode, (4, 9), (24, 80), COLORS)
    }

    #[test]
    fn xterm_modify_other_keys_opts_in_and_clears() {
        let mut parser = QueryParser::default();
        assert!(feed_mode(&mut parser, b"\x1b[>4;2m").is_empty());
        assert_eq!(parser.modify_other_keys_level(), 2);
        assert!(parser.extended_keys());
        assert!(feed_mode(&mut parser, b"\x1b[>4m").is_empty());
        assert_eq!(parser.modify_other_keys_level(), 0);
        assert!(!parser.extended_keys());
        assert!(feed_mode(&mut parser, b"\x1b[>4;2m").is_empty());
        assert!(parser.extended_keys());
        assert!(feed_mode(&mut parser, b"\x1b[>4;m").is_empty());
        assert!(!parser.extended_keys());
        assert!(feed_mode(&mut parser, b"\x1b[>4;2m").is_empty());
        assert!(feed_mode(&mut parser, b"\x1b[>4;0m").is_empty());
        assert!(!parser.extended_keys());

        assert!(feed_mode(&mut parser, b"\x1b[>4;9m").is_empty());
        assert_eq!(parser.modify_other_keys_level(), 3);
        assert!(parser.extended_keys(), "levels above 3 clamp to level 3");
        assert!(feed_mode(&mut parser, b"\x1b[>1;2m").is_empty());
        assert!(parser.extended_keys(), "other xterm resources are ignored");
    }

    #[test]
    fn mode_tracking_is_chunk_safe_and_resettable() {
        for (sequence, level) in [(b"\x1b[>4;1m".as_slice(), 1), (b"\x1b[>4;2m", 2)] {
            for split in 0..=sequence.len() {
                let mut parser = QueryParser::default();
                parser.track_modes(&sequence[..split]);
                parser.track_modes(&sequence[split..]);
                assert_eq!(parser.modify_other_keys_level(), level, "split {split}");
            }
        }

        let mut parser = QueryParser::default();
        parser.track_modes(b"\x1b[>4;2m");
        parser.track_modes(b"\x1b[>4;0m");
        assert_eq!(parser.modify_other_keys_level(), 0);
        parser.track_modes(b"\x1b[>4;1m");
        parser.track_modes(b"\x1bc");
        assert_eq!(parser.modify_other_keys_level(), 0);
    }

    #[test]
    fn fresh_escape_aborts_oversized_csi_and_split_ris_resets_modes() {
        let mut parser = QueryParser::default();
        parser.track_modes(b"\x1b[>4;2m");
        let mut oversized = b"\x1b[".to_vec();
        // Parameter bytes only: `x` is a CSI final byte and would end it.
        oversized.extend(std::iter::repeat_n(b'1', MAX_QUERY_CONTROL + 1));
        parser.track_modes(&oversized);
        assert!(matches!(parser.state, StreamState::DiscardCsi));
        parser.track_modes(b"\x1b");
        parser.track_modes(b"c");
        assert_eq!(parser.modify_other_keys_level(), 0);
    }

    #[test]
    fn synchronized_update_commits_keyboard_modes_at_its_end() {
        let mut parser = QueryParser::default();
        parser.track_modes(b"\x1b[?2026hnew\x1b[>4;2m");
        assert_eq!(parser.modify_other_keys_level(), 0);
        parser.track_modes(b"\x1b[?2026l");
        assert_eq!(parser.modify_other_keys_level(), 2);
    }

    #[test]
    fn kitty_push_pop_and_set_modes_track_disambiguation_flag() {
        let mut parser = QueryParser::default();
        assert!(feed_mode(&mut parser, b"\x1b[>1u").is_empty());
        assert!(parser.extended_keys());
        assert!(feed_mode(&mut parser, b"\x1b[<u").is_empty());
        assert!(!parser.extended_keys());
        assert!(feed_mode(&mut parser, b"\x1b[>0u").is_empty());
        assert!(!parser.extended_keys());

        assert!(feed_mode(&mut parser, b"\x1b[=1;1u").is_empty());
        assert!(
            parser.extended_keys(),
            "set mode on an empty stack is implicit"
        );
        assert!(feed_mode(&mut parser, b"\x1b[=1;3u").is_empty());
        assert!(!parser.extended_keys());

        assert!(feed_mode(&mut parser, b"\x1b[>1u\x1b[=2;2u").is_empty());
        assert!(parser.extended_keys(), "mode 2 ORs flags into the top");
        assert!(feed_mode(&mut parser, b"\x1b[=2;3u").is_empty());
        assert!(
            parser.extended_keys(),
            "clearing flag 2 keeps disambiguation (flag 1)"
        );
        assert!(feed_mode(&mut parser, b"\x1b[=3;3u").is_empty());
        assert!(!parser.extended_keys(), "mode 3 clears flags from the top");
    }

    #[test]
    fn kitty_set_mode_updates_the_implicit_base_flags() {
        let mut parser = QueryParser::default();
        assert!(feed_mode(&mut parser, b"\x1b[=1;1u").is_empty());
        assert!(parser.extended_keys());
        assert_eq!(parser.keyboard.kitty_len, 0);
        assert!(feed_mode(&mut parser, b"\x1b[=1;3u").is_empty());
        assert!(!parser.extended_keys());
        assert_eq!(parser.keyboard.kitty_len, 0);
    }

    #[test]
    fn kitty_stack_is_bounded_and_pops_saturate() {
        let mut parser = QueryParser::default();
        for _ in 0..9 {
            assert!(feed_mode(&mut parser, b"\x1b[>1u").is_empty());
        }
        assert_eq!(parser.keyboard.kitty_len, 8);
        assert!(parser.extended_keys());
        for _ in 0..9 {
            assert!(feed_mode(&mut parser, b"\x1b[<u").is_empty());
        }
        assert_eq!(parser.keyboard.kitty_len, 0);
        assert!(!parser.extended_keys());
    }

    #[test]
    fn keyboard_modes_are_chunk_safe_resettable_and_not_parsed_in_strings() {
        let mode = b"\x1b[>4;2m";
        for split in 0..=mode.len() {
            let mut parser = QueryParser::default();
            assert!(feed_mode(&mut parser, &mode[..split]).is_empty());
            assert!(feed_mode(&mut parser, &mode[split..]).is_empty());
            assert!(parser.extended_keys(), "split {split}");
        }

        let mut parser = QueryParser::default();
        assert!(feed_mode(&mut parser, b"\x1b]0;\x1b[>4;2m\x07").is_empty());
        assert!(!parser.extended_keys());
        assert!(feed_mode(&mut parser, b"\x1b[>4;2m").is_empty());
        assert!(parser.extended_keys());
        assert!(feed_mode(&mut parser, b"\x1bc").is_empty());
        assert!(!parser.extended_keys());
        assert!(feed_mode(&mut parser, b"\x1b[>4;2m").is_empty());
        parser.reset();
        assert!(!parser.extended_keys());
    }

    #[test]
    fn malformed_and_oversized_keyboard_modes_do_not_change_state() {
        let mut parser = QueryParser::default();
        assert!(feed_mode(&mut parser, b"\x1b[>4;2m").is_empty());
        for malformed in [
            b"\x1b[>4;2:3m".as_slice(),
            b"\x1b[>4;4294967296m".as_slice(),
        ] {
            assert!(feed_mode(&mut parser, malformed).is_empty());
            assert!(parser.extended_keys(), "{malformed:?}");
        }
        assert!(feed_mode(&mut parser, b"\x1b[>4;0m").is_empty());

        assert!(feed_mode(&mut parser, b"\x1b[>0u").is_empty());
        assert_eq!(parser.keyboard.kitty_len, 1);
        for malformed in [b"\x1b[>1:2u".as_slice(), b"\x1b[=;1u".as_slice()] {
            assert!(feed_mode(&mut parser, malformed).is_empty());
            assert!(!parser.extended_keys(), "{malformed:?}");
            assert_eq!(parser.keyboard.kitty_len, 1, "{malformed:?}");
            assert_eq!(parser.keyboard.kitty[0], 0, "{malformed:?}");
        }

        let mut oversized = b"\x1b[>4;".to_vec();
        oversized.extend(std::iter::repeat_n(b'0', MAX_QUERY_CONTROL));
        oversized.extend_from_slice(b"2m");
        assert!(feed_mode(&mut parser, &oversized).is_empty());
        assert!(!parser.extended_keys());
    }

    #[test]
    fn corner_relay_probe_is_not_answered_again_by_the_query_scanner() {
        let mut relay = crate::kitty_relay::KittyRelay::default();
        let mut parser = QueryParser::default();
        let mut relay_replies = Vec::new();
        let mut query_replies = Vec::new();
        relay.feed_with(
            b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\",
            |piece| match piece {
                crate::kitty_relay::Piece::Emulator(bytes) => {
                    query_replies.extend(parser.feed(&bytes, (4, 9), (24, 80), COLORS))
                }
                crate::kitty_relay::Piece::GfxAnswer(bytes) => relay_replies.extend(bytes),
                crate::kitty_relay::Piece::GfxDisplay(bytes)
                | crate::kitty_relay::Piece::GfxOther(bytes) => {
                    query_replies.extend(parser.feed(&bytes, (4, 9), (24, 80), COLORS));
                }
                crate::kitty_relay::Piece::Rejected => {}
                crate::kitty_relay::Piece::GfxNoop => {}
            },
        );
        assert!(relay_replies.starts_with(b"\x1b_Gi=31;"));
        assert!(query_replies.is_empty());
    }
}
