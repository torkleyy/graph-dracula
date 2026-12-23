//! Tells the user why the app stopped. Release builds have no console on Windows, and nobody reads the one of an
//! app that was started from a file manager.

use crate::{config, time};
use std::{
    io::IsTerminal,
    panic,
    process::{Command, Stdio},
    sync::Once,
    time::SystemTime,
};

/// Internal option: shows the text after it in a dialog. The app that stops starts itself with it, because its own
/// main thread may be the one that failed, or wait for that one.
pub const SHOW: &str = "--show-error";

/// Reports panics on all threads. They end the app in release builds.
pub fn panics() {
    let print = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        print(info);
        failure(&format!("Graph Dracula stopped because of an internal error.\n\n{info}"));
    }));
}

/// Explains why the window cannot open or stay open.
pub fn stopped(e: &eframe::Error) {
    let hint = match e {
        eframe::Error::Glutin(_) | eframe::Error::NoGlutinConfigs(..) | eframe::Error::OpenGL(_) => {
            "\n\nIt draws with OpenGL, which needs a graphics driver. Some virtual machines and remote desktops have none."
        }
        _ => "",
    };
    failure(&format!("Graph Dracula could not go on.{hint}\n\n{e}"));
}

/// Logs and shows why the app stops.
fn failure(text: &str) {
    // Several threads may fail for the same reason. The others wait here, as the first one to leave ends the app.
    static FIRST: Once = Once::new();
    FIRST.call_once(|| {
        let log = config::dir().join("error.log");
        let _ = std::fs::create_dir_all(config::dir());
        let more = match std::fs::write(&log, format!("{}\n\n{text}\n", build())) {
            Ok(()) => format!("\n\nThis text is also in {}", log.display()),
            Err(_) => String::new(),
        };
        show(&format!("{text}{more}\n\nPlease report it at {}/issues", env!("CARGO_PKG_REPOSITORY")));
    });
}

fn build() -> String {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let t = time::fields(now.as_nanos() as i64);
    let (version, os, arch) = (env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
    let date = format!("{}-{:02}-{:02} {:02}:{:02}:{:02}", t.year, t.month, t.day, t.hour, t.min, t.sec);
    format!("graph-dracula {version} on {os} {arch}, {date} UTC")
}

/// Prints a message, and shows it in a dialog if there is no terminal to read it in.
pub fn show(text: &str) {
    eprintln!("{text}");
    // Nobody is there to close the dialog of a scripted run.
    if std::io::stderr().is_terminal() || cfg!(feature = "script") {
        return;
    }
    if let Ok(app) = std::env::current_exe() {
        // Whoever reads the output of this process should not wait for the dialog.
        let quiet = || Stdio::null();
        let _ = Command::new(app).arg(SHOW).arg(text).stdin(quiet()).stdout(quiet()).stderr(quiet()).spawn();
    }
}

/// What the app does when it was started with `SHOW`.
pub fn dialog(text: &str) {
    let dialog = rfd::MessageDialog::new().set_level(rfd::MessageLevel::Error);
    dialog.set_title("Graph Dracula").set_description(text).show();
}
