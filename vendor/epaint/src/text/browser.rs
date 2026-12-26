//! What stands in for `harfrust` and `skrifa` in a web page, where the browser knows all about fonts.
//!
//! Only what the rest of epaint uses of these crates, with the same names, so that it can stay as it is.
//! See `browser_face.rs` for the part that does the work.

pub mod skrifa {
    /// The character, since the browser does not tell the numbers of its glyphs.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct GlyphId(u32);

    impl GlyphId {
        pub const NOTDEF: Self = Self(0);

        pub const fn new(id: u32) -> Self {
            Self(id)
        }

        pub const fn to_u32(self) -> u32 {
            self.0
        }
    }

    pub mod instance {
        /// Fonts that vary are not supported here, so there is only one.
        #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
        pub struct Location;
    }
}

pub mod harfrust {
    #[derive(Clone, Copy)]
    pub struct GlyphInfo {
        pub glyph_id: u32,

        /// Where the characters of the glyph start in the text.
        pub cluster: u32,
    }

    #[derive(Clone, Copy, Default)]
    pub struct GlyphPosition {
        pub x_advance: i32,
        pub x_offset: i32,
        pub y_offset: i32,
    }

    /// The glyphs of a text.
    #[derive(Default)]
    pub struct Buffer {
        infos: Vec<GlyphInfo>,
        positions: Vec<GlyphPosition>,
    }

    impl Buffer {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn push(&mut self, glyph_id: u32, cluster: u32, x_advance: i32) {
            self.infos.push(GlyphInfo { glyph_id, cluster });
            self.positions.push(GlyphPosition {
                x_advance,
                ..Default::default()
            });
        }

        /// Moves the last glyph and what comes after it apart.
        pub fn kern(&mut self, by: i32) {
            if let Some(last) = self.positions.last_mut() {
                last.x_advance += by;
            }
        }

        /// From left to right, a text in a script like Arabic begins with its last glyph.
        pub fn reverse(&mut self) {
            self.infos.reverse();
            self.positions.reverse();
        }

        pub fn clear(&mut self) {
            self.infos.clear();
            self.positions.clear();
        }

        pub fn glyph_infos(&self) -> &[GlyphInfo] {
            &self.infos
        }

        pub fn glyph_positions(&self) -> &[GlyphPosition] {
            &self.positions
        }
    }

    /// Only matters for scripts that are not supported here.
    pub struct BufferFlags;

    impl BufferFlags {
        pub const BEGINNING_OF_TEXT: Self = Self;
        pub const END_OF_TEXT: Self = Self;

        pub fn empty() -> Self {
            Self
        }
    }

    impl core::ops::BitOrAssign for BufferFlags {
        fn bitor_assign(&mut self, _: Self) {}
    }
}
