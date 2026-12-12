use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
};

#[derive(Default)]
pub struct FolderSizes {
    totals: HashMap<PathBuf, Option<u64>>,
    job: Option<SizeJob>,
}

struct SizeJob {
    path: PathBuf,
    canceled: Arc<AtomicBool>,
    result: Receiver<Option<u64>>,
}

impl Drop for SizeJob {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Relaxed);
    }
}

impl FolderSizes {
    pub fn refresh(&mut self) {
        self.totals.clear();
        if let Some(job) = &self.job {
            job.canceled.store(true, Ordering::Relaxed);
        }
    }

    pub fn request<'a>(&mut self, mut visible: impl Iterator<Item = &'a Path> + Clone) {
        if let Some(job) = &self.job {
            let result = match job.result.try_recv() {
                Ok(total) => total,
                Err(TryRecvError::Disconnected) => None,
                Err(TryRecvError::Empty) => {
                    if !visible.clone().any(|path| path == job.path) {
                        job.canceled.store(true, Ordering::Relaxed);
                    }
                    return;
                }
            };
            if !job.canceled.load(Ordering::Relaxed) {
                self.totals.insert(job.path.clone(), result);
            }
            self.job = None;
        }

        let Some(path) = visible.find(|path| !self.totals.contains_key(*path)) else {
            return;
        };
        let path = path.to_owned();
        let (sender, result) = mpsc::channel();
        let canceled = Arc::new(AtomicBool::new(false));
        let worker_path = path.clone();
        let worker_canceled = Arc::clone(&canceled);
        match std::thread::Builder::new()
            .name("folder-size".into())
            .spawn(move || {
                let total = directory_size(&worker_path, &worker_canceled);
                let _ = sender.send(total);
            }) {
            Ok(_) => {
                self.job = Some(SizeJob {
                    path,
                    canceled,
                    result,
                })
            }
            Err(_) => {
                self.totals.insert(path, None);
            }
        }
    }

    pub fn get(&self, path: &Path) -> Option<Option<u64>> {
        self.totals.get(path).copied()
    }
}

// Follow a displayed folder alias at its root, but skip links inside the tree.
fn directory_size(path: &Path, canceled: &AtomicBool) -> Option<u64> {
    let mut total = 0_u64;
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .follow_root_links(true)
    {
        if canceled.load(Ordering::Relaxed) {
            return None;
        }
        let entry = entry.ok()?;
        if entry.file_type().is_file() {
            total = total.saturating_add(entry.metadata().ok()?.len());
        }
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn folder_total_counts_nested_files_and_skips_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("child");
        fs::create_dir(&child).unwrap();
        fs::write(root.path().join(".hidden"), [0_u8; 9]).unwrap();
        fs::write(child.join("track"), [0_u8; 1024]).unwrap();
        let empty = root.path().join("empty");
        fs::create_dir(&empty).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.path(), child.join("back")).unwrap();

        let canceled = AtomicBool::new(false);
        assert_eq!(directory_size(root.path(), &canceled), Some(1033));
        assert_eq!(directory_size(&empty, &canceled), Some(0));
        canceled.store(true, Ordering::Relaxed);
        assert_eq!(directory_size(root.path(), &canceled), None);
    }
}
