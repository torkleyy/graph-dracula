//! A font face that the browser measures and draws. In a web page, this takes the place of `font_face.rs`, which needs
//! more than 1 MB of code for what every browser can do anyway.
//!
//! What [`crate::text::FontData`] has as its content is no font file here, but a text of three lines that says which
//! font of the page it is:
//!
//! ```text
//! 500 {}px "Some Sans", sans-serif
//! 1000 1025 -275 0
//! 20-7e a0-ac 2026
//! ```
//!
//! These are the value for `font` in CSS, with `{}` for the size; the units per em, the ascent, the descent and the line
//! gap; and the characters that the font has. The page has to load the font before its first use. All other characters
//! are left to the fallback of `eframe`.

use core::cell::RefCell;

use ahash::HashMap;
use ecolor::Color32;
use emath::{GuiRounding as _, OrderedFloat, vec2};
use wasm_bindgen::JsCast as _;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

use crate::{
    ColorImage, TextOptions,
    text::{
        FontTweak, GlyphBitmap, VariationCoords,
        browser::{harfrust, skrifa::GlyphId},
        font_data::Blob,
        glyph_atlas::SubpixelBin,
        styled_metrics::StyledMetrics,
        unicode::invisible_char,
    },
};

/// A glyph id and its advance, as resolved from a `char` in one [`FontFace`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlyphInfo {
    /// Is `None` for a special "invisible" glyph.
    pub(crate) id: Option<GlyphId>,

    /// In units of the font.
    pub advance_width_unscaled: OrderedFloat<f32>,
}

impl GlyphInfo {
    /// A valid, but invisible, glyph of zero-width.
    pub const INVISIBLE: Self = Self {
        id: None,
        advance_width_unscaled: OrderedFloat(0.0),
    };
}

/// Result of resolving a `char` to a [`GlyphId`] within a single [`FontFace`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum GlyphIdResolution {
    /// A real, visible glyph.
    Glyph(GlyphId),

    /// A valid char, but rendered as zero-width (control chars, joiners, …).
    Invisible,
}

/// Positioning info for a single glyph, ready for atlas allocation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShapedGlyph {
    pub glyph_id: GlyphId,

    /// Horizontal position of the glyph origin, in physical pixels.
    pub h_pos: f32,

    /// CJK glyphs skip subpixel positioning to save atlas space.
    pub is_cjk: bool,
}

// ----------------------------------------------------------------------------

/// Around the bounds that the browser tells, for the pixels at the edge.
const PADDING: f64 = 1.0;

/// Where the browser draws the glyphs.
struct Canvas {
    canvas: HtmlCanvasElement,
    context: CanvasRenderingContext2d,

    /// The font that is set. Setting it takes longer than most of the rest.
    font: String,
}

thread_local! {
    static CANVAS: RefCell<Option<Canvas>> = const { RefCell::new(None) };
}

/// `None` without a canvas, which no browser with WebGL lacks.
fn with_canvas<T>(font: &str, f: impl FnOnce(&mut Canvas) -> Option<T>) -> Option<T> {
    CANVAS.with_borrow_mut(|canvas| {
        if canvas.is_none() {
            *canvas = Canvas::new();
        }
        let canvas = canvas.as_mut()?;
        if canvas.font != font {
            canvas.context.set_font(font);
            font.clone_into(&mut canvas.font);
        }
        f(canvas)
    })
}

impl Canvas {
    fn new() -> Option<Self> {
        let document = web_sys::window()?.document()?;
        let canvas: HtmlCanvasElement = document.create_element("canvas").ok()?.dyn_into().ok()?;
        // On a Mac, texts would be bolder than the font. Only a canvas in the page can turn that off.
        let style = "display: none; -webkit-font-smoothing: antialiased; -moz-osx-font-smoothing: grayscale";
        canvas.set_attribute("style", style).ok()?;
        document.body()?.append_child(&canvas).ok()?;
        // Otherwise the pixels come from the graphics card, one glyph after the other.
        let options = js_sys::Object::new();
        js_sys::Reflect::set(&options, &"willReadFrequently".into(), &true.into()).ok()?;
        let context = canvas
            .get_context_with_context_options("2d", &options)
            .ok()??;
        Some(Self {
            canvas,
            context: context.unchecked_into(),
            font: String::new(),
        })
    }

    fn width(&self, text: &str) -> Option<f64> {
        Some(self.context.measure_text(text).ok()?.width())
    }

    fn draw(&mut self, text: &str, x_offset: f64) -> Option<GlyphBitmap> {
        let metrics = self.context.measure_text(text).ok()?;
        let left = (metrics.actual_bounding_box_left() - x_offset).ceil() + PADDING;
        let top = metrics.actual_bounding_box_ascent().ceil() + PADDING;
        let width = left + (metrics.actual_bounding_box_right() + x_offset).ceil() + PADDING;
        let height = top + metrics.actual_bounding_box_descent().ceil() + PADDING;
        let blank = metrics.actual_bounding_box_right() <= -metrics.actual_bounding_box_left();
        let most = crate::text::MAX_GLYPH_SIZE as f64;
        if blank || !(1.0..=most).contains(&width) || !(1.0..=most).contains(&height) {
            return None;
        }
        // A new size resets everything else.
        if (self.canvas.width() as f64) < width || (self.canvas.height() as f64) < height {
            self.canvas.set_width(self.canvas.width().max(width as u32));
            self.canvas
                .set_height(self.canvas.height().max(height as u32));
            self.context.set_font(&self.font);
        }
        self.context.set_fill_style_str("white");
        self.context.clear_rect(0.0, 0.0, width, height);
        self.context.fill_text(text, left + x_offset, top).ok()?;
        // The signature depends on this cfg.
        let image = core::cfg_select! {
            web_sys_unstable_apis => self.context.get_image_data(0, 0, width as i32, height as i32),
            _ => self.context.get_image_data(0.0, 0.0, width, height),
        };
        let bytes = image.ok()?.data().0;
        let coverage = |p: &[u8; 4]| Color32::from_rgba_premultiplied(p[3], p[3], p[3], p[3]);
        let pixels = bytes.as_chunks::<4>().0.iter().map(coverage).collect();
        Some(GlyphBitmap {
            image: ColorImage::new([width as usize, height as usize], pixels),
            offset_px: vec2(-left as f32, -top as f32),
            is_color: false,
        })
    }
}

// ----------------------------------------------------------------------------

/// Whether a letter belongs to a script like Arabic or Hebrew. These have blocks of their own.
fn is_from_right_to_left(letter: char) -> bool {
    matches!(letter as u32, 0x590..=0x8FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF)
}

/// A specific font face.
/// The interface uses points as the unit for everything.
pub struct FontFace {
    name: String,

    /// The value for `font` in CSS before and after the size.
    css: [String; 2],
    units_per_em: f32,
    ascent: f32,
    descent: f32,
    line_gap: f32,

    /// The characters that the font has, as ranges in order.
    characters: Vec<[u32; 2]>,
    tweak: FontTweak,
    subpixel_binning: bool,

    /// How far each character moves the next one, in units of the font.
    advances: HashMap<char, i32>,

    /// What two characters next to each other add to that.
    kerning: HashMap<[char; 2], i32>,
}

impl FontFace {
    pub fn new(
        options: TextOptions,
        name: String,
        font_data: Blob,
        _index: u32,
        tweak: FontTweak,
    ) -> Result<Self, Box<dyn core::error::Error>> {
        let wrong = || format!("{name:?} does not describe a font of the page");
        let text = core::str::from_utf8((*font_data).as_ref())?;
        let mut lines = text.lines();
        let mut line = || lines.next().ok_or_else(wrong);
        let (before, after) = line()?.split_once("{}").ok_or_else(wrong)?;
        let css = [before.to_owned(), after.to_owned()];
        let metrics = line()?
            .split(' ')
            .map(str::parse)
            .collect::<Result<Vec<f32>, _>>()?;
        let [units_per_em, ascent, descent, line_gap] = metrics[..] else {
            return Err(wrong().into());
        };
        let range = |r: &str| {
            let (first, last) = r.split_once('-').unwrap_or((r, r));
            Ok([
                u32::from_str_radix(first, 16)?,
                u32::from_str_radix(last, 16)?,
            ])
        };
        let characters = line()?
            .split(' ')
            .map(range)
            .collect::<Result<_, core::num::ParseIntError>>()?;
        Ok(Self {
            name,
            css,
            units_per_em,
            ascent,
            descent,
            line_gap,
            characters,
            subpixel_binning: tweak.subpixel_binning.unwrap_or(options.subpixel_binning),
            tweak,
            advances: Default::default(),
            kerning: Default::default(),
        })
    }

    pub(crate) fn set_options(&mut self, options: TextOptions) {
        self.subpixel_binning = self
            .tweak
            .subpixel_binning
            .unwrap_or(options.subpixel_binning);
    }

    /// The name the font was installed under, i.e. its key in `FontDefinitions::font_data`.
    #[inline]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Scale factor from the font's unscaled units to `scale` (points or pixels).
    #[inline]
    pub(crate) fn px_scale_factor(&self, scale: f32) -> f32 {
        scale / self.units_per_em
    }

    /// An un-ordered iterator over all supported characters.
    pub fn characters(&self) -> impl Iterator<Item = char> + '_ {
        self.characters
            .iter()
            .flat_map(|[first, last]| *first..=*last)
            .filter_map(char::from_u32)
    }

    fn has(&self, c: char) -> bool {
        let next = self
            .characters
            .partition_point(|[_, last]| *last < c as u32);
        self.characters
            .get(next)
            .is_some_and(|[first, _]| *first <= c as u32)
    }

    /// Resolve a `char` to a [`GlyphId`] within this face.
    ///
    /// `\t` and thin spaces share `' '`s glyph id (they just have a custom advance).
    pub(super) fn glyph_id_resolution(&self, c: char) -> Option<GlyphIdResolution> {
        let glyph = |c: char| GlyphIdResolution::Glyph(GlyphId::new(c as u32));
        match c {
            '\t' | '\u{2009}' | '\u{202F}' => self.has(' ').then(|| glyph(' ')),
            _ if invisible_char(c) => Some(GlyphIdResolution::Invisible),
            _ => self.has(c).then(|| glyph(c)),
        }
    }

    /// The font in CSS, at a size in pixels.
    fn css(&self, size: f32) -> String {
        let [before, after] = &self.css;
        format!("{before}{size}{after}")
    }

    /// The width of a text in units of the font.
    fn measure(&self, text: &str) -> i32 {
        // At this size, a pixel is a unit.
        let width = with_canvas(&self.css(self.units_per_em), |c| c.width(text));
        width.unwrap_or_default().round() as i32
    }

    fn advance(&mut self, c: char) -> i32 {
        if let Some(advance) = self.advances.get(&c) {
            return *advance;
        }
        let advance = self.measure(c.encode_utf8(&mut [0; 4]));
        self.advances.insert(c, advance);
        advance
    }

    fn kern(&mut self, pair: [char; 2]) -> i32 {
        if let Some(by) = self.kerning.get(&pair) {
            return *by;
        }
        let both = self.measure(&String::from_iter(pair));
        let by = both - self.advance(pair[0]) - self.advance(pair[1]);
        self.kerning.insert(pair, by);
        by
    }

    /// `\n` will result in `None`.
    pub(super) fn glyph_info(&mut self, c: char, _: &StyledMetrics) -> Option<GlyphInfo> {
        let GlyphIdResolution::Glyph(id) = self.glyph_id_resolution(c)? else {
            return Some(GlyphInfo::INVISIBLE);
        };
        let advance = match c {
            '\t' => self.tweak.tab_size * self.advance(' ') as f32,
            '\u{2009}' | '\u{202F}' => self.tweak.thin_space_width * self.advance(' ') as f32,
            _ => self.advance(c) as f32,
        };
        Some(GlyphInfo {
            id: Some(id),
            advance_width_unscaled: advance.into(),
        })
    }

    /// The box in place of chars that no face has.
    #[expect(clippy::unused_self)]
    pub(super) fn notdef_glyph_info(&self, _: &StyledMetrics) -> GlyphInfo {
        GlyphInfo {
            id: Some(GlyphId::NOTDEF),
            advance_width_unscaled: (0.6 * self.units_per_em).into(),
        }
    }

    pub fn styled_metrics(
        &self,
        pixels_per_point: f32,
        font_size: f32,
        _: &VariationCoords,
    ) -> StyledMetrics {
        let pt_scale_factor = self.px_scale_factor(font_size * self.tweak.scale);
        let ascent = (self.ascent * pt_scale_factor).round_ui();
        let descent = (self.descent * pt_scale_factor).round_ui();
        let line_gap = (self.line_gap * pt_scale_factor).round_ui();
        let scale = font_size * self.tweak.scale * pixels_per_point;
        let y_offset_in_points = ((font_size * self.tweak.scale * self.tweak.y_offset_factor)
            + self.tweak.y_offset)
            .round_ui();
        StyledMetrics {
            pixels_per_point,
            px_scale_factor: self.px_scale_factor(scale),
            scale,
            y_offset_in_points,
            ascent,
            row_height: ascent - descent + line_gap,
            location: Default::default(),
            location_hash: Default::default(),
        }
    }

    pub(crate) fn tweak(&self) -> &FontTweak {
        &self.tweak
    }

    /// Whether to render this face at up to four sub-pixel offsets.
    #[inline]
    pub(crate) fn subpixel_binning(&self) -> bool {
        self.subpixel_binning
    }

    #[expect(clippy::unused_self)]
    pub(crate) fn is_color_glyph(&self, _: &StyledMetrics, _: GlyphId) -> bool {
        false
    }

    /// Puts the glyphs of a text into `buffer`.
    pub(crate) fn shape(&mut self, text: &str, buffer: &mut harfrust::Buffer) {
        use unicode_segmentation::UnicodeSegmentation as _;

        let mut before = None;
        for (at, cluster) in text.grapheme_indices(true) {
            // An accent of its own, as in the file names of macOS, becomes one character with its letter if there is one.
            // What only tells how to show or join characters is nothing by itself.
            let whole = (!cluster.is_ascii() && cluster.chars().nth(1).is_some()).then(|| {
                let shown = |c: &char| !matches!(c, '\u{200C}' | '\u{200D}' | '\u{FE00}'..='\u{FE0F}');
                let shown: String = cluster.chars().filter(shown).collect();
                let whole = String::from(js_sys::JsString::from(shown).normalize("NFC"));
                let mut chars = whole.chars();
                // Anything else is for the fallback, which gets the cluster as a whole.
                let one = chars.next().filter(|_| chars.next().is_none());
                one.unwrap_or('\n').to_string()
            });
            let chars = whole.as_deref().unwrap_or(cluster);
            for (i, c) in chars.char_indices() {
                let start = (at + i) as u32;
                match self.glyph_id_resolution(c) {
                    Some(GlyphIdResolution::Glyph(id)) => {
                        if let Some(b) = before {
                            buffer.kern(self.kern([b, c]));
                        }
                        buffer.push(id.to_u32(), start, self.advance(c));
                        before = Some(c);
                    }
                    Some(GlyphIdResolution::Invisible) => buffer.push(' ' as u32, start, 0),
                    // A hyphen that only shows where a line breaks, which is nowhere.
                    None if c == '\u{AD}' => buffer.push(' ' as u32, start, 0),
                    // Spaces of all widths, which the browser knows.
                    None if c.is_whitespace() && c != '\n' => {
                        buffer.push(' ' as u32, start, self.advance(c));
                        before = None;
                    }
                    None => {
                        buffer.push(GlyphId::NOTDEF.to_u32(), start, 0);
                        before = None;
                    }
                }
            }
        }
        if text.chars().find(|c| c.is_alphabetic()).is_some_and(is_from_right_to_left) {
            buffer.reverse();
        }
    }

    /// Render a glyph to a bitmap.
    ///
    /// Not cached: see [`crate::text::glyph_atlas::GlyphAtlas::allocate_outline`].
    pub(crate) fn rasterize_glyph(
        &self,
        metrics: &StyledMetrics,
        glyph_id: GlyphId,
        bin: SubpixelBin,
    ) -> Option<GlyphBitmap> {
        let Some(c) = char::from_u32(glyph_id.to_u32()).filter(|c| *c != '\0') else {
            return Some(missing(metrics.scale));
        };
        if c == ' ' {
            return None;
        }
        let css = self.css(metrics.scale);
        with_canvas(&css, |canvas| {
            canvas.draw(c.encode_utf8(&mut [0; 4]), bin.as_float() as f64)
        })
    }
}

/// An empty box.
fn missing(size: f32) -> GlyphBitmap {
    let line = (size / 16.0).round().max(1.0) as usize;
    let [width, height] = [0.5, 0.7].map(|part| (size * part).ceil() as usize);
    let edge = |at: usize, of: usize| at < line || at + line >= of;
    let pixels = (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .map(|(x, y)| {
            if edge(x, width) || edge(y, height) {
                Color32::WHITE
            } else {
                Color32::TRANSPARENT
            }
        })
        .collect();
    GlyphBitmap {
        image: ColorImage::new([width, height], pixels),
        offset_px: vec2((size * 0.05).round(), -(height as f32)),
        is_color: false,
    }
}
