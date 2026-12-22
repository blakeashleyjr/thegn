//! Terminal modes and cursor appearance a frontend needs beyond the cell grid.

/// The kitty keyboard protocol's progressive-enhancement flags the program on
/// the PTY currently has pushed (`CSI > flags u`, `CSI = flags ; mode u`).
///
/// Bit values are the protocol's own, so [`KittyFlags::bits`] is exactly what
/// the program would read back from `CSI ? u`. `KittyFlags::default()` is `0`:
/// legacy encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct KittyFlags(u8);

impl KittyFlags {
    /// No enhancement: legacy key encoding.
    pub const NONE: KittyFlags = KittyFlags(0);
    /// Bit 1: Esc, alt/ctrl-modified text keys and every non-text key use CSI.
    pub const DISAMBIGUATE: KittyFlags = KittyFlags(0b0_0001);
    /// Bit 2: key repeat and release events are reported.
    pub const REPORT_EVENT_TYPES: KittyFlags = KittyFlags(0b0_0010);
    /// Bit 4: shifted and base-layout key codes accompany escape-coded keys.
    pub const REPORT_ALTERNATE_KEYS: KittyFlags = KittyFlags(0b0_0100);
    /// Bit 8: every key, text keys included, is reported as an escape code.
    pub const REPORT_ALL_KEYS: KittyFlags = KittyFlags(0b0_1000);
    /// Bit 16: escape-coded text keys carry the text they produce.
    pub const REPORT_ASSOCIATED_TEXT: KittyFlags = KittyFlags(0b1_0000);

    /// Build from the protocol's bitmask; bits above 16 are dropped.
    pub const fn from_bits(bits: u8) -> KittyFlags {
        KittyFlags(bits & 0b1_1111)
    }

    /// The protocol's bitmask.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// No flag is set (legacy encoding).
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Every bit of `other` is set.
    pub const fn contains(self, other: KittyFlags) -> bool {
        self.0 & other.0 == other.0
    }

    /// Union of two flag sets.
    #[must_use]
    pub const fn union(self, other: KittyFlags) -> KittyFlags {
        KittyFlags(self.0 | other.0)
    }
}

impl std::ops::BitOr for KittyFlags {
    type Output = KittyFlags;
    fn bitor(self, rhs: KittyFlags) -> KittyFlags {
        self.union(rhs)
    }
}

/// The cursor shape a program selected with DECSCUSR (`CSI Ps SP q`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum CursorShape {
    #[default]
    Block,
    Beam,
    Underline,
    /// An unfilled block, used by renderers for an unfocused pane. Programs
    /// cannot request it; it is part of the type so a GUI can name it.
    Hollow,
}

/// Cursor appearance requested by the program. Whether to draw it at all is
/// [`PaneEmulator::cursor_visible`](crate::emulator::PaneEmulator::cursor_visible).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct CursorStyle {
    pub shape: CursorShape,
    /// DECSCUSR's blinking variants (odd `Ps` values), or DECSET 12.
    pub blinking: bool,
}
