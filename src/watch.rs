//! Notices when open files change, by looking at them once a second. That needs no dependency and also
//! works on network drives.

use crate::doc::tables_in;
use eframe::egui;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, SystemTime},
};

/// Differs after a file was written; `None` if there is no file.
pub type Stamp = Option<(SystemTime, u64)>;

/// The files of each tab, and their stamp from when they were read.
type Watched = Vec<(Vec<PathBuf>, Stamp)>;

/// The stamp of one file, or of several or a folder as a whole.
pub fn stamp(paths: &[PathBuf]) -> Stamp {
    let listed;
    let files = match paths {
        [dir] if dir.is_dir() => {
            listed = tables_in(dir).ok()?;
            &listed
        }
        _ => paths,
    };
    files.iter().try_fold((SystemTime::UNIX_EPOCH, 0), |(time, size), path| {
        let m = std::fs::metadata(path).ok()?;
        Some((time.max(m.modified().ok()?), size + m.len()))
    })
}

pub struct Watch {
    files: Arc<Mutex<Watched>>,
    changed: mpsc::Receiver<Vec<PathBuf>>,
}

impl Watch {
    pub fn new(ctx: &egui::Context) -> Self {
        let (tx, changed) = mpsc::channel();
        let files: Arc<Mutex<Watched>> = Arc::default();
        // A page is not told about changes, and has no threads.
        if cfg!(target_arch = "wasm32") {
            return Self { files, changed };
        }
        let (list, ctx) = (files.clone(), ctx.clone());
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(1));
                // Not locked while looking, since a network drive may take its time.
                let files = list.lock().unwrap().clone();
                for (paths, read) in files {
                    // A file that is gone may be on its way back, so what was read stays.
                    let now = stamp(&paths);
                    if now.is_some() && now != read {
                        if tx.send(paths).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                }
            }
        });
        Self { files, changed }
    }

    pub fn set(&self, files: Watched) {
        *self.files.lock().unwrap() = files;
    }

    pub fn changed(&self) -> Vec<Vec<PathBuf>> {
        self.changed.try_iter().collect()
    }
}
