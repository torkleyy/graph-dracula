//! Notices when open files change, by looking at them once a second. That needs no dependency and also
//! works on network drives.

use eframe::egui;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, SystemTime},
};

/// Differs after a file was written; `None` if there is no file.
pub type Stamp = Option<(SystemTime, u64)>;

pub fn stamp(path: &Path) -> Stamp {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

pub struct Watch {
    /// The files, and their stamps from when they were read.
    files: Arc<Mutex<Vec<(PathBuf, Stamp)>>>,
    changed: mpsc::Receiver<PathBuf>,
}

impl Watch {
    pub fn new(ctx: &egui::Context) -> Self {
        let (tx, changed) = mpsc::channel();
        let files: Arc<Mutex<Vec<(PathBuf, Stamp)>>> = Arc::default();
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
                for (path, read) in files {
                    // A file that is gone may be on its way back, so what was read stays.
                    let now = stamp(&path);
                    if now.is_some() && now != read {
                        if tx.send(path).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                }
            }
        });
        Self { files, changed }
    }

    pub fn set(&self, files: Vec<(PathBuf, Stamp)>) {
        *self.files.lock().unwrap() = files;
    }

    pub fn changed(&self) -> Vec<PathBuf> {
        self.changed.try_iter().collect()
    }
}
