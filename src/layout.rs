//! The layouts to choose from. They share the drawing and differ in sizes, colours and in where
//! the names and values of the channels stand (see `names.rs`).

use crate::theme::Theme;
use eframe::egui::{Color32, FontFamily, FontId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    #[default]
    Tracks,
    Paper,
    Instrument,
}

/// Sizes are in points.
pub struct Metrics {
    /// Space around everything.
    pub pad: f32,
    /// The y axes. The left one grows with the names of lanes if they stand there.
    pub left: f32,
    pub right: f32,
    /// Right of the plots if there is no right axis.
    pub margin: f32,
    /// Above each plot.
    pub header: f32,
    pub gap: f32,
    pub radius: f32,
    pub lane: f32,
    /// Part of a lane that a bit leaves free above and below.
    pub bit_pad: f32,
    pub x_axis: f32,
    /// From the last plot down to the labels of the x axis.
    pub x_label: f32,
    pub half_width: f32,
    /// The names stand in a column left of the plots.
    pub column: bool,
    /// Every plot has its own frame, and the readout follows the pointer.
    pub framed: bool,
    /// Every plot is a card with readouts, gradients and glow.
    pub cards: bool,
}

pub struct Tones {
    pub window: Color32,
    pub plot: Color32,
    pub grid: Color32,
    pub zero: Color32,
    pub edge: Color32,
    pub tick: Color32,
}

impl Layout {
    pub const ALL: [(Layout, &'static str, &'static str); 3] = [
        (Layout::Tracks, "Tracks", "Names and values next to their lines and lanes"),
        (Layout::Paper, "Paper", "Plots fill the window, with floating legends and values at the pointer"),
        (Layout::Instrument, "Instrument", "Large values above each plot"),
    ];

    pub fn metrics(self) -> Metrics {
        match self {
            Layout::Tracks => Metrics {
                pad: 10.0,
                left: 48.0,
                right: 48.0,
                margin: 16.0,
                header: 12.0,
                gap: 12.0,
                radius: 12.0,
                lane: 21.0,
                bit_pad: 0.1,
                x_axis: 44.0,
                x_label: 7.0,
                half_width: 0.85,
                column: true,
                framed: false,
                cards: false,
            },
            Layout::Paper => Metrics {
                pad: 14.0,
                left: 58.0,
                right: 46.0,
                margin: 2.0,
                header: 0.0,
                gap: 14.0,
                radius: 7.0,
                lane: 20.0,
                bit_pad: 0.1,
                x_axis: 40.0,
                x_label: 7.0,
                half_width: 0.95,
                column: false,
                framed: true,
                cards: false,
            },
            Layout::Instrument => Metrics {
                pad: 12.0,
                left: 66.0,
                right: 50.0,
                margin: 16.0,
                header: 56.0,
                gap: 22.0,
                radius: 14.0,
                lane: 17.0,
                bit_pad: 0.3,
                x_axis: 40.0,
                x_label: 17.0,
                half_width: 1.0,
                column: false,
                framed: false,
                cards: true,
            },
        }
    }

    pub fn tones(self, t: &Theme) -> Tones {
        let mix = |a: Color32, b: Color32, part: f32| a.lerp_to_gamma(b, part);
        let white = Color32::WHITE;
        let (window, plot, grid, zero, edge) = match (self, t.dark) {
            (Layout::Tracks, true) => (t.crust, t.base, mix(t.base, t.surface0, 0.55), t.surface1, t.surface0),
            (Layout::Paper, true) => {
                (t.base, mix(t.crust, t.mantle, 0.4), mix(t.base, t.surface0, 0.65), t.surface2, t.surface1)
            }
            (Layout::Instrument, true) => {
                let plot = mix(t.crust, t.mantle, 0.6);
                let grid = mix(plot, t.surface0, 0.5);
                (mix(Color32::BLACK, t.crust, 0.62), plot, grid, t.surface1, grid)
            }
            // White plots, unlike in Catppuccin, let the lines stand out.
            (Layout::Tracks, false) => {
                (mix(t.mantle, t.base, 0.3), white, mix(t.base, white, 0.2), t.surface1, t.crust)
            }
            (Layout::Paper, false) => {
                (mix(t.base, white, 0.3), white, mix(t.mantle, white, 0.1), t.surface2, t.surface0)
            }
            (Layout::Instrument, false) => {
                (mix(t.mantle, t.base, 0.4), white, mix(t.base, white, 0.2), t.surface1, mix(t.crust, white, 0.3))
            }
        };
        Tones { window, plot, grid, zero, edge, tick: if self == Layout::Paper { t.subtext } else { t.overlay } }
    }
}

pub fn medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("medium".into()))
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}
