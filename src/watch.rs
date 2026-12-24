//! Notices when open files change, by looking at them once a second. That needs no dependency and also
//! works on network drives.

use crate::doc::{Input, with_folders};
use eframe::egui;
use engine::source::Source;
use std::{
    borrow::Cow,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, SystemTime},
};

/// The bytes at the start and the end of a file that are compared.
const COMPARED: usize = 4096;
/// Reading more than this at once is faster as a whole, which uses all cores.
const MOST: u64 = 8 << 20;

/// Where a text file ended when it was read, to tell whether it only got longer.
#[derive(Clone)]
pub struct End {
    size: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

engine::pack!(End { size, head, tail });

impl End {
    /// None if the last line may still be incomplete.
    pub fn of(content: &dyn Source) -> Option<Self> {
        let size = content.size();
        let read = |at| content.read(at, COMPARED).ok().map(Cow::into_owned);
        let (head, tail) = (read(0)?, read(size.saturating_sub(COMPARED as u64))?);
        // With two bytes for each character, a line break has a zero.
        (tail.last() == Some(&b'\n') && !head.contains(&0)).then_some(Self { size, head, tail })
    }

    /// The whole lines that were added since, and the new end. None if something else has changed.
    pub fn more(&self, path: &Path) -> Option<(Vec<u8>, Self)> {
        let mut file = File::open(path).ok()?;
        let size = file.metadata().ok()?.len();
        if size <= self.size || size - self.size > MOST {
            return None;
        }
        let mut read = |at: u64, size: usize| {
            let mut part = vec![0; size];
            file.seek(SeekFrom::Start(at)).and_then(|_| file.read_exact(&mut part)).ok().map(|()| part)
        };
        if read(0, self.head.len())? != self.head {
            return None;
        }
        let mut new = read(self.size - self.tail.len() as u64, self.tail.len() + (size - self.size) as usize)?;
        if !new.starts_with(&self.tail) {
            return None;
        }
        new.truncate(new.iter().rposition(|b| *b == b'\n')? + 1);
        let tail = new[new.len().saturating_sub(COMPARED)..].to_vec();
        let lines = new.split_off(self.tail.len());
        Some((lines.clone(), Self { size: self.size + lines.len() as u64, head: self.head.clone(), tail }))
    }
}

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
    fn a_file_that_gets_longer() {
        let path = std::env::temp_dir().join(format!("graph-dracula-longer-{}.csv", std::process::id()));
        let open = |text: &str| {
            std::fs::write(&path, text).unwrap();
            Doc::open(&path.clone().into(), &Open::Matching).unwrap().remove(0)
        };
        let start: String = (0..2000).map(|i| format!("{i},{}\n", i % 7)).collect();
        let start = format!("ms,v\n{start}");
        let mut doc = open(&start);
        let mut write = |text: &str| {
            std::fs::write(&path, format!("{start}{text}")).unwrap();
            let (lines, end) = doc.end.as_ref()?.more(&path)?;
            doc.append(&lines, end).then_some(doc.table.rows)
        };
        assert_eq!(write("2000,1\n2001,"), Some(2001));
        assert_eq!(write("2000,1\n2001,12\n2002,2.5\n"), Some(2003));
        // Something else has changed, or the column is no number any more.
        assert_eq!(write("2000,1\n2001,13\n2002,2.5\n2003,3\n"), None);
        assert_eq!(doc.table.columns[1].decimals, 1);
        let mut doc = open("ms,v\n1,2\n2,3\n");
        std::fs::write(&path, "ms,v\n1,2\n2,3\n3,off\n").unwrap();
        let (lines, end) = doc.end.as_ref().unwrap().more(&path).unwrap();
        assert!(!doc.append(&lines, end) && doc.table.rows == 2);
        assert!(open("ms,v\n1,2\n2,3").end.is_none());
        std::fs::remove_file(&path).unwrap();
    }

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
