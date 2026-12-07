use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::sync::mpsc::{self, Sender, Receiver};
use lofty::file::AudioFile;
use rand::seq::SliceRandom;
use rand::Rng;
use rand::thread_rng;

type DurationWorker = (Sender<PathBuf>, Receiver<(PathBuf, Option<u64>)>);

pub struct PlaybackQueue {
    pub items: Vec<PathBuf>,
    pub current_index: Option<usize>,
    pub shuffle_indices: Vec<usize>,
    durations: HashMap<PathBuf, Option<u64>>,
    duration_worker: Option<DurationWorker>,
}

impl PlaybackQueue {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            current_index: None,
            shuffle_indices: Vec::new(),
            durations: HashMap::new(),
            duration_worker: None,
        }
    }

    /// Probe only requested rows, once per path, without blocking terminal rendering.
    pub fn duration(&mut self, path: &Path) -> Option<u64> {
        if let Some((_, results)) = &self.duration_worker {
            for (path, duration) in results.try_iter() {
                self.durations.insert(path, duration);
            }
        }
        if let Some(duration) = self.durations.get(path) {
            return *duration;
        }
        let (requests, _) = self.duration_worker.get_or_insert_with(|| {
            let (requests, incoming) = mpsc::channel::<PathBuf>();
            let (results, completed) = mpsc::channel();
            std::thread::spawn(move || {
                for path in incoming {
                    let duration = lofty::probe::Probe::open(&path)
                        .and_then(|probe| probe.read()).ok()
                        .map(|file| file.properties().duration().as_secs())
                        .filter(|&seconds| seconds > 0);
                    if results.send((path, duration)).is_err() { break; }
                }
            });
            (requests, completed)
        });
        if requests.send(path.to_path_buf()).is_ok() {
            self.durations.insert(path.to_path_buf(), None);
        }
        None
    }

    pub fn add(&mut self, path: PathBuf) {
        if !self.items.contains(&path) { self.append_unique(path); }
    }

    fn append_unique(&mut self, path: PathBuf) {
        self.items.push(path);
        if !self.shuffle_indices.is_empty() {
            let after = self.current_index
                .and_then(|curr| self.shuffle_indices.iter().position(|&x| x == curr))
                .map_or(0, |pos| pos + 1);
            let at = thread_rng().gen_range(after..=self.shuffle_indices.len());
            self.shuffle_indices.insert(at, self.items.len() - 1);
        }
    }

    pub fn add_many(&mut self, paths: Vec<PathBuf>) {
        // One membership index per batch replaces a full queue scan per file.
        let mut seen: std::collections::HashSet<PathBuf> = self.items.iter().cloned().collect();
        self.items.reserve(paths.len());
        for path in paths {
            if seen.insert(path.clone()) { self.append_unique(path); }
        }
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.current_index = None;
        self.shuffle_indices.clear();
    }

    pub fn current_track(&self) -> Option<PathBuf> {
        self.current_index.and_then(|idx| self.items.get(idx).cloned())
    }

    pub fn next(&mut self, shuffle: bool) -> Option<PathBuf> {
        if self.items.is_empty() {
            return None;
        }

        if shuffle {
            // Si los índices no cuadran con el tamaño actual, los regeneramos
            if self.shuffle_indices.is_empty() || self.shuffle_indices.len() != self.items.len() {
                self.regenerate_shuffle_indices();
            }

            // Buscamos la posición actual dentro del orden shuffleado y avanzamos uno
            if let Some(curr) = self.current_index
                && let Some(pos) = self.shuffle_indices.iter().position(|&x| x == curr) {
                    let next_pos = pos + 1;
                    if next_pos < self.shuffle_indices.len() {
                        let idx = self.shuffle_indices[next_pos];
                        self.current_index = Some(idx);
                        return Some(self.items[idx].clone());
                    }
                }

            // Si ya no hay siguiente en el shuffle, arrancamos desde el primero del orden shuffleado
            if !self.shuffle_indices.is_empty() {
                let idx = self.shuffle_indices[0];
                self.current_index = Some(idx);
                return Some(self.items[idx].clone());
            }
        } else {
            if let Some(curr) = self.current_index {
                let next_idx = curr + 1;
                if next_idx < self.items.len() {
                    self.current_index = Some(next_idx);
                    return Some(self.items[next_idx].clone());
                }
            } else {
                self.current_index = Some(0);
                return Some(self.items[0].clone());
            }
        }
        None
    }

    pub fn prev(&mut self, shuffle: bool) -> Option<PathBuf> {
        if self.items.is_empty() {
            return None;
        }

        if shuffle {
            if self.shuffle_indices.is_empty() || self.shuffle_indices.len() != self.items.len() {
                self.regenerate_shuffle_indices();
            }

            // Ojo: si pos == 0 no entramos al if, entonces caemos al último del shuffle
            if let Some(curr) = self.current_index
                && let Some(pos) = self.shuffle_indices.iter().position(|&x| x == curr)
                    && pos > 0 {
                        let prev_pos = pos - 1;
                        let idx = self.shuffle_indices[prev_pos];
                        self.current_index = Some(idx);
                        return Some(self.items[idx].clone());
                    }
            if !self.shuffle_indices.is_empty() {
                let idx = self.shuffle_indices[self.shuffle_indices.len() - 1];
                self.current_index = Some(idx);
                return Some(self.items[idx].clone());
            }
        } else {
            if let Some(curr) = self.current_index {
                if curr > 0 {
                    let prev_idx = curr - 1;
                    self.current_index = Some(prev_idx);
                    return Some(self.items[prev_idx].clone());
                }
            } else {
                self.current_index = Some(0);
                return Some(self.items[0].clone());
            }
        }
        None
    }

    pub fn shuffle_items(&mut self) {
        self.regenerate_shuffle_indices();
    }

    // Arma un orden random de índices; si hay canción actual, la ponemos primero
    // para que no se corte lo que está sonando
    fn regenerate_shuffle_indices(&mut self) {
        let mut indices: Vec<usize> = (0..self.items.len()).collect();
        indices.shuffle(&mut thread_rng());
        if let Some(curr) = self.current_index {
            if let Some(pos) = indices.iter().position(|&x| x == curr) {
                indices.remove(pos);
            }
            indices.insert(0, curr);
        }
        self.shuffle_indices = indices;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_queue_add_clear() {
        let mut queue = PlaybackQueue::new();
        queue.add(PathBuf::from("song1.mp3"));
        queue.add(PathBuf::from("song2.mp3"));
        queue.add(PathBuf::from("song1.mp3"));
        assert_eq!(queue.items.len(), 2);

        queue.clear();
        assert_eq!(queue.items.len(), 0);
        assert_eq!(queue.current_index, None);
    }

    #[test]
    fn shuffle_order_is_ready_before_playback_and_survives_adds() {
        let mut queue = PlaybackQueue::new();
        for i in 0..50 {
            queue.add(PathBuf::from(format!("song{i}.mp3")));
        }
        queue.current_index = Some(10);
        queue.shuffle_items();
        assert_eq!(queue.shuffle_indices[0], 10);
        assert_ne!(queue.shuffle_indices, (0..50).collect::<Vec<_>>());

        queue.add(PathBuf::from("late.mp3"));
        let mut sorted = queue.shuffle_indices.clone();
        sorted.sort();
        assert_eq!(sorted, (0..51).collect::<Vec<_>>());
        assert_eq!(queue.shuffle_indices[0], 10);
    }

    #[test]
    fn shuffled_playback_follows_the_visible_order_after_manual_selection() {
        let mut queue = PlaybackQueue::new();
        queue.add_many((0..5).map(|i| PathBuf::from(format!("song{i}.mp3"))).collect());
        queue.shuffle_indices = vec![3, 1, 4, 0, 2];
        queue.current_index = Some(1);
        for index in [4, 0, 2, 3, 1] {
            assert_eq!(queue.next(true), Some(queue.items[index].clone()));
        }
        assert_eq!(queue.prev(true), Some(queue.items[3].clone()));
        assert_eq!(queue.shuffle_indices, vec![3, 1, 4, 0, 2]);
    }

    #[test]
    fn test_queue_navigation() {
        let mut queue = PlaybackQueue::new();
        queue.add(PathBuf::from("song1.mp3"));
        queue.add(PathBuf::from("song2.mp3"));
        queue.add(PathBuf::from("song3.mp3"));

        assert_eq!(queue.next(false), Some(PathBuf::from("song1.mp3")));
        assert_eq!(queue.current_index, Some(0));

        assert_eq!(queue.next(false), Some(PathBuf::from("song2.mp3")));
        assert_eq!(queue.current_index, Some(1));

        assert_eq!(queue.prev(false), Some(PathBuf::from("song1.mp3")));
        assert_eq!(queue.current_index, Some(0));

        queue.current_index = Some(2);
        assert_eq!(queue.next(false), None);
    }
}

#[cfg(test)]
mod batch_performance_tests {
    use super::*;
    #[test]
    fn batches_deduplicate_and_preserve_the_current_shuffle_prefix() {
        let mut queue = PlaybackQueue::new();
        queue.add_many(vec!["a".into(), "b".into(), "a".into()]);
        queue.current_index = Some(1);
        queue.regenerate_shuffle_indices();
        let position = queue.shuffle_indices.iter().position(|&i| i == 1).unwrap();
        let prefix = queue.shuffle_indices[..=position].to_vec();
        queue.add_many(vec!["b".into(), "c".into(), "c".into(), "d".into()]);
        assert_eq!(queue.items, [PathBuf::from("a"), "b".into(), "c".into(), "d".into()]);
        assert_eq!(queue.current_track(), Some(PathBuf::from("b")));
        assert_eq!(queue.shuffle_indices[..prefix.len()], prefix);
        let mut sorted = queue.shuffle_indices.clone(); sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
    }

    #[test]
    #[ignore = "manual bulk queue benchmark"]
    fn bulk_enqueue_probe() {
        let paths = (0..10_000).map(|i| PathBuf::from(format!("/music/album/track-{i:05}.mp3"))).collect();
        let mut queue = PlaybackQueue::new();
        let start = std::time::Instant::now();
        queue.add_many(paths);
        eprintln!("enqueue-10000: {:.3} ms", start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(queue.items.len(), 10_000);
    }
}
