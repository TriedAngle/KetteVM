/// ECMAScript strict vs sloppy semantics, as seen by runtime helpers
/// (`[[Set]]`, `delete`, ...).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanguageMode {
    Sloppy = 0,
    Strict = 1,
}

impl LanguageMode {
    #[inline(always)]
    pub const fn from_strict(strict: bool) -> Self {
        if strict { Self::Strict } else { Self::Sloppy }
    }

    /// Decode from the 2-bit field stored on `CallableInfoObject`.
    #[inline(always)]
    pub const fn from_bits(bits: u8) -> Self {
        if bits == Self::Strict as u8 {
            Self::Strict
        } else {
            Self::Sloppy
        }
    }

    #[inline(always)]
    pub const fn is_strict(self) -> bool {
        matches!(self, Self::Strict)
    }
}
