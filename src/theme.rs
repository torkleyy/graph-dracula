//! Catppuccin palettes (https://catppuccin.com, MIT) and their mapping onto egui.

use eframe::egui::{self, Color32, CornerRadius, Stroke, epaint::Shadow};
use serde::{Deserialize, Serialize};

pub const ACCENTS: [&str; 14] = [
    "rosewater",
    "flamingo",
    "pink",
    "mauve",
    "red",
    "maroon",
    "peach",
    "yellow",
    "green",
    "teal",
    "sky",
    "sapphire",
    "blue",
    "lavender",
];

/// Accents in the order they are given to channels. Ordered by search so that neighbours
/// stay apart in all four flavours, also with red-green colour blindness (OKLab ΔE ≥ 10).
pub const SERIES: [u8; 14] = [12, 6, 2, 7, 3, 4, 10, 8, 13, 5, 9, 1, 11, 0];

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Choice {
    #[default]
    System,
    Latte,
    Frappe,
    Macchiato,
    Mocha,
}

impl Choice {
    pub const ALL: [(Choice, &'static str); 5] = [
        (Choice::System, "Follow system"),
        (Choice::Latte, "Latte"),
        (Choice::Frappe, "Frappé"),
        (Choice::Macchiato, "Macchiato"),
        (Choice::Mocha, "Mocha"),
    ];

    pub fn theme(self, system_dark: bool) -> &'static Theme {
        match self {
            Choice::System if system_dark => &MOCHA,
            Choice::System | Choice::Latte => &LATTE,
            Choice::Frappe => &FRAPPE,
            Choice::Macchiato => &MACCHIATO,
            Choice::Mocha => &MOCHA,
        }
    }
}

pub struct Theme {
    pub dark: bool,
    accents: [Color32; 14],
    pub text: Color32,
    pub subtext: Color32,
    pub overlay: Color32,
    pub surface2: Color32,
    pub surface1: Color32,
    pub surface0: Color32,
    pub base: Color32,
    pub mantle: Color32,
    pub crust: Color32,
}

const fn rgb(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

const fn flavour(dark: bool, a: [u32; 14], n: [u32; 9]) -> Theme {
    let mut accents = [Color32::BLACK; 14];
    let mut i = 0;
    while i < 14 {
        accents[i] = rgb(a[i]);
        i += 1;
    }
    Theme {
        dark,
        accents,
        text: rgb(n[0]),
        subtext: rgb(n[1]),
        overlay: rgb(n[2]),
        surface2: rgb(n[3]),
        surface1: rgb(n[4]),
        surface0: rgb(n[5]),
        base: rgb(n[6]),
        mantle: rgb(n[7]),
        crust: rgb(n[8]),
    }
}

static LATTE: Theme = flavour(
    false,
    [
        0xdc8a78, 0xdd7878, 0xea76cb, 0x8839ef, 0xd20f39, 0xe64553, 0xfe640b, 0xdf8e1d, 0x40a02b, 0x179299, 0x04a5e5,
        0x209fb5, 0x1e66f5, 0x7287fd,
    ],
    [0x4c4f69, 0x6c6f85, 0x8c8fa1, 0xacb0be, 0xbcc0cc, 0xccd0da, 0xeff1f5, 0xe6e9ef, 0xdce0e8],
);
static FRAPPE: Theme = flavour(
    true,
    [
        0xf2d5cf, 0xeebebe, 0xf4b8e4, 0xca9ee6, 0xe78284, 0xea999c, 0xef9f76, 0xe5c890, 0xa6d189, 0x81c8be, 0x99d1db,
        0x85c1dc, 0x8caaee, 0xbabbf1,
    ],
    [0xc6d0f5, 0xa5adce, 0x838ba7, 0x626880, 0x51576d, 0x414559, 0x303446, 0x292c3c, 0x232634],
);
static MACCHIATO: Theme = flavour(
    true,
    [
        0xf4dbd6, 0xf0c6c6, 0xf5bde6, 0xc6a0f6, 0xed8796, 0xee99a0, 0xf5a97f, 0xeed49f, 0xa6da95, 0x8bd5ca, 0x91d7e3,
        0x7dc4e4, 0x8aadf4, 0xb7bdf8,
    ],
    [0xcad3f5, 0xa5adcb, 0x8087a2, 0x5b6078, 0x494d64, 0x363a4f, 0x24273a, 0x1e2030, 0x181926],
);
static MOCHA: Theme = flavour(
    true,
    [
        0xf5e0dc, 0xf2cdcd, 0xf5c2e7, 0xcba6f7, 0xf38ba8, 0xeba0ac, 0xfab387, 0xf9e2af, 0xa6e3a1, 0x94e2d5, 0x89dceb,
        0x74c7ec, 0x89b4fa, 0xb4befe,
    ],
    [0xcdd6f4, 0xa6adc8, 0x7f849c, 0x585b70, 0x45475a, 0x313244, 0x1e1e2e, 0x181825, 0x11111b],
);

/// A channel colour: an accent that adapts to the theme, or a fixed one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Ink {
    Accent(u8),
    Fixed([u8; 3]),
}

impl Ink {
    pub fn series(i: usize) -> Self {
        Self::Accent(SERIES[i % SERIES.len()])
    }

    pub fn parse(s: &str) -> Option<Self> {
        if let Some(i) = ACCENTS.iter().position(|a| a.eq_ignore_ascii_case(s)) {
            return Some(Self::Accent(i as u8));
        }
        let hex = s.strip_prefix('#').filter(|h| h.len() == 6)?;
        let v = u32::from_str_radix(hex, 16).ok()?;
        Some(Self::Fixed([(v >> 16) as u8, (v >> 8) as u8, v as u8]))
    }

    pub fn name(self) -> String {
        match self {
            Self::Accent(i) => ACCENTS[i as usize].to_owned(),
            Self::Fixed([r, g, b]) => format!("#{r:02x}{g:02x}{b:02x}"),
        }
    }
}

impl Theme {
    pub fn ink(&self, ink: Ink) -> Color32 {
        match ink {
            Ink::Accent(i) => self.accents[i as usize],
            Ink::Fixed([r, g, b]) => Color32::from_rgb(r, g, b),
        }
    }

    pub fn accent(&self) -> Color32 {
        self.accents[3]
    }

    pub fn error(&self) -> Color32 {
        self.accents[4]
    }

    pub fn warning(&self) -> Color32 {
        self.accents[6]
    }

    /// Behind the names, and the open tab, which is part of the same surface.
    pub fn window(&self) -> Color32 {
        if self.dark { self.mantle.lerp_to_gamma(self.base, 0.3) } else { self.mantle.lerp_to_gamma(self.crust, 0.4) }
    }

    /// Behind the other tabs. Darker, so that the open one stands out.
    pub fn bar(&self) -> Color32 {
        if self.dark { self.crust } else { self.crust.lerp_to_gamma(self.surface0, 0.7) }
    }

    /// Behind the lines. Darker or lighter than in Catppuccin, so that they stand out.
    pub fn plot(&self) -> Color32 {
        if self.dark { Color32::BLACK.lerp_to_gamma(self.crust, 0.75) } else { Color32::WHITE }
    }

    pub fn grid(&self) -> Color32 {
        if self.dark { self.plot().lerp_to_gamma(self.surface0, 0.38) } else { self.mantle }
    }

    /// Around the plots and between them.
    pub fn edge(&self) -> Color32 {
        self.surface0
    }

    /// Fingers need more room than a mouse does.
    pub fn apply(&self, ctx: &egui::Context, touch: bool) {
        let mut v = if self.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
        let accent = self.accent();
        v.panel_fill = self.window();
        v.window_fill = self.plot();
        v.window_stroke = Stroke::new(1.0, self.surface1);
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(8);
        let shade = if self.dark { 90 } else { 40 };
        v.window_shadow = Shadow { offset: [0, 6], blur: 20, spread: 0, color: Color32::from_black_alpha(shade) };
        v.popup_shadow = Shadow { offset: [0, 3], blur: 10, spread: 0, color: Color32::from_black_alpha(shade) };
        v.extreme_bg_color = self.crust;
        v.text_edit_bg_color = Some(if self.dark { self.surface0 } else { self.base });
        v.faint_bg_color = self.surface0;
        v.code.bg_color = self.surface0;
        v.hyperlink_color = self.accents[12];
        v.warn_fg_color = self.warning();
        v.error_fg_color = self.error();
        v.weak_text_color = Some(self.overlay);
        v.selection.bg_fill = accent.gamma_multiply(0.35);
        v.selection.stroke = Stroke::new(1.0, self.text);
        let w = &mut v.widgets;
        for (s, bg, border, fg) in [
            (&mut w.noninteractive, self.mantle, self.surface0, self.subtext),
            (&mut w.inactive, Color32::TRANSPARENT, Color32::TRANSPARENT, self.text),
            (&mut w.hovered, self.surface1, Color32::TRANSPARENT, self.text),
            (&mut w.active, self.surface2, Color32::TRANSPARENT, self.text),
            (&mut w.open, self.surface1, Color32::TRANSPARENT, self.text),
        ] {
            s.bg_fill = bg;
            s.weak_bg_fill = bg;
            s.bg_stroke = Stroke::new(1.0, border);
            s.fg_stroke = Stroke::new(1.0, fg);
            s.corner_radius = CornerRadius::same(6);
            s.expansion = 0.0;
        }
        // Buttons are plain text until hovered, but an empty checkbox has to be visible.
        w.inactive.bg_fill = self.surface1;
        ctx.set_theme(if self.dark { egui::Theme::Dark } else { egui::Theme::Light });
        ctx.all_styles_mut(|s| {
            s.visuals = v.clone();
            s.spacing.item_spacing = egui::vec2(6.0, 5.0);
            s.spacing.button_padding = if touch { egui::vec2(9.0, 9.0) } else { egui::vec2(8.0, 3.0) };
            s.spacing.interact_size.y = if touch { 36.0 } else { 22.0 };
            s.interaction.resize_grab_radius_side = if touch { 14.0 } else { 5.0 };
            s.interaction.selectable_labels = false;
            for font in s.text_styles.values_mut() {
                font.size = match font.size {
                    x if x > 15.0 => 17.0,
                    x if x < 11.0 => 11.0,
                    _ => 13.0,
                };
                font.family = egui::FontFamily::Proportional;
            }
        });
        ctx.options_mut(|o| {
            let usual = egui::InputOptions::default();
            // A finger rolls a little during a tap, and phones open menus sooner.
            o.input_options.max_click_dist = if touch { 12.0 } else { usual.max_click_dist };
            o.input_options.max_click_duration = if touch { 0.5 } else { usual.max_click_duration };
        });
    }
}

pub fn medium(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name("medium".into()))
}

pub fn semibold(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name("semibold".into()))
}

/// Asks the system for a font with a character that ours lack. Finding out which fonts there are takes a good part of the
/// time that the app needs to start, so it waits for the first such character.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub struct SystemFonts(std::sync::OnceLock<egui_system_font_provider::SystemFontProvider>);

#[cfg(not(target_arch = "wasm32"))]
impl egui::FontProvider for SystemFonts {
    fn font_for(&self, request: &egui::FallbackRequest<'_>) -> Option<egui::FontInsert> {
        self.0.get_or_init(Default::default).font_for(request)
    }
}

/// `Ui::menu_button`. All menus share its code, of which there would be a copy for each one otherwise.
pub fn menu<'a>(
    ui: &mut egui::Ui,
    label: impl egui::IntoAtoms<'a>,
    content: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let content: Box<dyn FnOnce(&mut egui::Ui) + '_> = Box::new(content);
    ui.menu_button(label, content).response
}

/// Three weights of a subset of IBM Plex Sans. Its digits all have the same width.
pub fn fonts() -> egui::FontDefinitions {
    let mut f = egui::FontDefinitions::empty();
    #[cfg(not(target_arch = "wasm32"))]
    let files = [
        ("regular", &include_bytes!("../assets/Sans-Regular.ttf")[..]),
        ("medium", &include_bytes!("../assets/Sans-Medium.ttf")[..]),
        ("semibold", &include_bytes!("../assets/Sans-SemiBold.ttf")[..]),
    ]
    .map(|(name, file)| (name, egui::FontData::from_static(file)));
    // The browser draws the texts, so these only name the fonts of the page, see vendor/README.md.
    #[cfg(target_arch = "wasm32")]
    let files = [("regular", 400), ("medium", 500), ("semibold", 600)].map(|(name, weight)| {
        let font = format!("{weight} {{}}px {WEB_FONT}, system-ui, sans-serif\n{METRICS}\n{CHARACTERS}");
        (name, egui::FontData::from_owned(font.into_bytes()))
    });
    for (name, data) in files {
        f.font_data.insert(name.into(), data.into());
        f.families.insert(egui::FontFamily::Name(name.into()), vec![name.into()]);
    }
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        f.families.insert(family, vec!["regular".into()]);
    }
    f
}

/// What web/index.html calls the fonts.
#[cfg(target_arch = "wasm32")]
pub const WEB_FONT: &str = "Sans";

/// The units per em of the fonts, their ascent, descent and line gap.
#[cfg(any(test, target_arch = "wasm32"))]
const METRICS: &str = "1000 1025 -275 0";

/// The characters in the fonts.
#[cfg(any(test, target_arch = "wasm32"))]
const CHARACTERS: &str = "20-7e a0-ac ae-148 14a-17f 391-3a1 3a3-3ce 2013-2014 2018-2019 201c-201e 2020 2022 2026 2030 \
                          2032-2033 2070 2074 2080-2084 20ac 2122 2126 2190-2193 2206 2211-2212 221a 221e 2248 2260 \
                          2264-2265 2713";

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::text::{Fonts, TextOptions};

    /// The web version has no other way to know them.
    #[test]
    fn the_web_version_knows_the_fonts() {
        let hex = |s: &str| u32::from_str_radix(s, 16).unwrap();
        let range = |r: &str| r.split_once('-').map_or_else(|| hex(r)..=hex(r), |(a, b)| hex(a)..=hex(b));
        let known: Vec<char> = CHARACTERS.split(' ').flat_map(range).filter_map(char::from_u32).collect();
        let metrics: Vec<f32> = METRICS.split(' ').map(|n| n.parse().unwrap()).collect();
        let mut fonts = Fonts::new(TextOptions::default(), fonts());
        for font in [egui::FontId::proportional(1000.0), medium(1000.0), semibold(1000.0)] {
            let mut view = fonts.with_pixels_per_point(1.0);
            assert_eq!(view.characters(&font.family).keys().copied().collect::<Vec<_>>(), known);
            assert_eq!(view.row_height(&font) * metrics[0] / 1000.0, metrics[1] - metrics[2] + metrics[3]);
            let line = view.layout_no_wrap("x".into(), font, Color32::WHITE);
            assert_eq!(line.rows[0].glyphs[0].font_ascent * metrics[0] / 1000.0, metrics[1]);
        }
    }
}
