//! Notices when open files change, by looking at them once a second. That needs no dependency and also
//! works on network drives.

use crate::doc::{Input, with_folders};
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

/// The stamp of one file, or of several and the files in folders as a whole. The others count if some are missing.
pub fn stamp(paths: &[PathBuf]) -> Stamp {
    let files = with_folders(&paths.iter().cloned().map(Input::from).collect::<Vec<_>>()).ok()?;
    let stamps = files.iter().filter_map(|f| {
        let m = std::fs::metadata(&f.path).ok()?;
        Some((m.modified().ok()?, m.len()))
    });
    stamps.reduce(|a, b| (a.0.max(b.0), a.1 + b.1))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{Doc, Open};

    #[test]
    fn a_folder_changes_with_its_files() {
        let dir = std::env::temp_dir().join(format!("graph-dracula-folder-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        let folder = [dir.clone()];
        let inputs = folder.clone().map(crate::doc::Input::from);
        let rows = || Doc::open_files(&inputs, false, &Open::Matching).map(|d| (d[0].table.rows, d[0].joined));
        assert!(rows().is_err());
        write("a.csv", "time,v\n2025-01-01 00:00:00,5\n2025-01-01 00:00:01,7\n");
        write("notes.txt", "not a table");
        assert_eq!(rows().unwrap(), (2, 1));
        let first = stamp(&folder);
        write("b.csv", "time,v\n2025-01-02 00:00:00,5\n2025-01-02 00:00:01,7\n");
        let second = stamp(&folder);
        assert!(first.is_some() && first != second);
        assert_eq!(rows().unwrap(), (4, 2));
        write("b.csv", "time,v\n2025-01-02 00:00:00,5\n2025-01-02 00:00:01,7\n2025-01-02 00:00:02,8\n");
        assert_ne!(stamp(&folder), second);
        // A folder and a file next to it, of which one may be gone.
        let beside = dir.with_extension("csv");
        std::fs::write(&beside, "time,w\n2025-01-03 00:00:00,5\n").unwrap();
        let both = [dir.clone(), beside.clone()];
        let inputs = both.clone().map(crate::doc::Input::from);
        let docs = Doc::open_files(&inputs, true, &Open::Matching).unwrap();
        assert_eq!((docs[0].table.rows, docs[0].joined), (6, 3));
        std::fs::remove_file(&beside).unwrap();
        assert!(stamp(&both).is_some() && stamp(&both) == stamp(&folder));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
