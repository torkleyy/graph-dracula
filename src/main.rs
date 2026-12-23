//! Graph Dracula: a fast viewer for time series in CSV files.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod axis;
mod config;
mod csv;
mod doc;
mod draw;
mod expr;
mod gpu;
mod layout;
mod names;
mod par;
mod plots;
#[cfg(feature = "script")]
mod script;
mod series;
mod theme;
mod time;
mod watch;

use eframe::egui;
use std::path::PathBuf;

const USAGE: &str = "\
Usage: graph-dracula [--config FILE] [CSV …]

  --config FILE   use this config instead of choosing one by its [match] rules
  --version       print the version
  --help          print this text";

fn main() -> eframe::Result {
    let mut files = Vec::new();
    let mut config = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--help" | "-h") => {
                println!("{USAGE}\n\nConfigs are read from {}", config::config_dir().display());
                return Ok(());
            }
            Some("--version" | "-V") => {
                println!("graph-dracula {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            Some("--config" | "-c") => match args.next() {
                Some(p) => config = Some(PathBuf::from(p)),
                None => {
                    eprintln!("--config needs a file\n\n{USAGE}");
                    std::process::exit(2);
                }
            },
            Some(o) if o.starts_with("--") => {
                eprintln!("Unknown option {o}\n\n{USAGE}");
                std::process::exit(2);
            }
            _ => files.push(PathBuf::from(a)),
        }
    }
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size(config::Settings::load().window.unwrap_or([1280.0, 820.0]))
        .with_min_inner_size([560.0, 360.0])
        .with_icon(icon())
        .with_drag_and_drop(true);
    #[cfg(feature = "script")]
    let viewport = viewport.with_active(false);
    let options = eframe::NativeOptions { viewport, renderer: eframe::Renderer::Glow, ..Default::default() };
    eframe::run_native("Graph Dracula", options, Box::new(|cc| Ok(Box::new(app::App::new(cc, files, config)))))
}

/// A plotted curve on a rounded tile, drawn here to avoid shipping an image decoder.
fn icon() -> egui::IconData {
    const N: usize = 128;
    let mut rgba = Vec::with_capacity(N * N * 4);
    for y in 0..N {
        for x in 0..N {
            let (u, v) = ((x as f32 + 0.5) / N as f32 * 2.0 - 1.0, (y as f32 + 0.5) / N as f32 * 2.0 - 1.0);
            let corner = egui::vec2((u.abs() - 0.5).max(0.0), (v.abs() - 0.5).max(0.0)).length();
            let tile = ((0.42 - corner) * N as f32 / 2.0).clamp(0.0, 1.0);
            // Two waves, like fangs.
            let wave = |phase: f32, height: f32| {
                let f = |u: f32| -(u * 5.0 + phase).cos() * height;
                let slope = (f(u + 0.01) - f(u - 0.01)) / 0.02;
                let d = (v - f(u)).abs() / (1.0 + slope * slope).sqrt();
                ((0.075 - d) * N as f32 / 2.0).clamp(0.0, 1.0) * if u.abs() < 0.72 { 1.0 } else { 0.0 }
            };
            let mut c = [30.0, 30.0, 46.0];
            for (a, ink) in [(wave(1.2, 0.3), [250.0, 179.0, 135.0]), (wave(0.0, 0.45), [203.0, 166.0, 247.0])] {
                for k in 0..3 {
                    c[k] = c[k] * (1.0 - a) + ink[k] * a;
                }
            }
            rgba.extend([c[0] as u8, c[1] as u8, c[2] as u8, (tile * 255.0) as u8]);
        }
    }
    egui::IconData { rgba, width: N as u32, height: N as u32 }
}
