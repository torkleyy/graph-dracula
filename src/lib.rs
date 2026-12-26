//! Graph Dracula: a fast viewer for time series in CSV and other files. The program itself is in `start`.

mod app;
mod ask;
mod axis;
mod config;
mod connect;
mod doc;
mod events;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
mod folder;
mod gpu;
mod icon;
mod limits;
mod load;
mod names;
mod plots;
mod quit;
#[cfg(not(target_arch = "wasm32"))]
mod report;
#[cfg(feature = "script")]
mod script;
mod source;
mod stream;
mod theme;
mod watch;
#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(target_arch = "wasm32")]
mod worker;
mod zone;

// Everything that goes through all the rows, see engine/Cargo.toml. These read as if they were modules of the app.
use engine::{csv, draw, expr, formats, join, live, numbers, par, series, time, timeline};

#[cfg(not(target_arch = "wasm32"))]
use eframe::egui;
#[cfg(not(target_arch = "wasm32"))]
use std::{path::PathBuf, process::ExitCode};

#[cfg(not(target_arch = "wasm32"))]
const USAGE: &str = "\
Usage: graph-dracula [--join] [--config FILE] [FILE, folder or live stream …]

  --join          show the files as one timeline, as is done with those in a folder
  --config FILE   use this config instead of choosing one by its [match] rules;
                  without files, load from the [source] that it names
  --version       print the version
  --help          print this text

Live streams, of which each line is a row:
  tcp://HOST:PORT                     connect to a server
  tcp://:PORT                         wait for connections
  udp://:PORT                         wait for datagrams
  serial:///dev/ttyUSB0?baud=115200   a serial port; on Windows serial://COM3
  -                                   the standard input";

/// Ends the app because of a wrong option.
#[cfg(not(target_arch = "wasm32"))]
fn refuse(problem: &str) -> ExitCode {
    report::show(&format!("{problem}\n\n{USAGE}"));
    ExitCode::from(2)
}

#[cfg(target_arch = "wasm32")]
pub fn main() {
    web::start();
}

#[cfg(not(target_arch = "wasm32"))]
pub fn main() -> ExitCode {
    let (mut files, mut streams) = (Vec::new(), Vec::new());
    let mut config = None;
    let mut join = false;
    let mut args = std::env::args_os().skip(1).peekable();
    if args.next_if(|a| a == report::SHOW).is_some() {
        report::dialog(&args.next().unwrap_or_default().to_string_lossy());
        return ExitCode::SUCCESS;
    }
    report::panics();
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--help" | "-h") => {
                println!("{USAGE}\n\nConfigs are read from {}", config::config_dir().display());
                return ExitCode::SUCCESS;
            }
            Some("--version" | "-V") => {
                println!("graph-dracula {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            Some("--join" | "-j") => join = true,
            Some("--config" | "-c") => match args.next() {
                Some(p) => config = Some(PathBuf::from(p)),
                None => return refuse("--config needs a file"),
            },
            Some(o) if o.starts_with("--") => return refuse(&format!("Unknown option {o}")),
            text => match text.and_then(stream::Address::parse) {
                Some(Ok(address)) => streams.push(address),
                Some(Err(e)) => return refuse(&e),
                None => files.push(PathBuf::from(a)),
            },
        }
    }
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size(config::Settings::load().window.unwrap_or([1280.0, 820.0]))
        .with_min_inner_size([560.0, 360.0])
        .with_icon(icon::draw(128))
        .with_drag_and_drop(true);
    #[cfg(feature = "script")]
    let viewport = viewport.with_active(false);
    // The app brings its own way to them, see `theme::SystemFonts`.
    let system_font_fallback = false;
    let renderer = eframe::Renderer::Glow;
    let options = eframe::NativeOptions { viewport, renderer, system_font_fallback, ..Default::default() };
    let app =
        Box::new(
            |cc: &eframe::CreationContext| Ok(Box::new(app::App::new(cc, files, streams, config, join)) as Box<_>),
        );
    match eframe::run_native("Graph Dracula", options, app) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            report::stopped(&e);
            ExitCode::FAILURE
        }
    }
}
