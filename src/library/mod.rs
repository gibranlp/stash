use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::FileType;
use lofty::tag::TagType;
use serde::{Deserialize, Serialize};
use notify::{RecommendedWatcher, RecursiveMode, Watcher, Config as NotifyConfig};

use crate::collections::Collections;
use crate::config::resolve_path;
use crate::events::Event;
use crate::search::matches_audio_extension;
use crate::stats::ListenStats;

// ── Library cache ─────────────────────────────────────────────────────────────
// Persists tag data keyed by path. Each entry includes the file's mtime so we
// can skip re-reading tags for files that haven't changed.

#[derive(Serialize, Deserialize)]
struct CachedTrack {
    mtime:        u64,
    title:        Option<String>,
    artist:       Option<String>,
    album:        Option<String>,
    track:        Option<u32>,
    year:         Option<u32>,
    genre:        Option<String>,
    duration_secs: Option<u64>,
}

type CacheMap = HashMap<PathBuf, CachedTrack>;

fn cache_path() -> Option<PathBuf> {
    dirs::config_dir().map(|p| p.join("stash").join("library_cache.json"))
}

fn load_cache() -> CacheMap {
    cache_path()
        .and_then(|p| std::fs::read_to_string(&p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_cache(cache: &CacheMap) {
    if let Some(p) = cache_path() {
        if let Some(parent) = p.parent() { let _ = std::fs::create_dir_all(parent); }
        if let Ok(s) = serde_json::to_string(cache) {
            let _ = std::fs::write(p, s);
        }
    }
}

fn file_mtime(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub const SMART_PLAYLISTS: &[&str] = &[
    "Most Played",
    "Top 100",
    "Most Skipped",
    "Favorite Genre",
    "By Artist",
    "By Album",
    "Stats",
    DUPLICATED_PLAYLIST,
];

pub const DUPLICATED_PLAYLIST: &str = "Duplicated";

fn duplicate_track_indices(tracks: &[LibraryTrack]) -> Vec<usize> {
    fn normalize(value: &str) -> String {
        value.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
    }

    let mut candidates: Vec<_> = tracks.iter().enumerate().filter_map(|(index, track)| {
        let duration = track.duration_secs.filter(|duration| *duration > 0)?;
        let title = normalize(track.title.as_deref()?);
        if title.is_empty() {
            return None;
        }
        let artist = normalize(track.artist.as_deref().unwrap_or_default());
        Some((title, artist, duration, &track.path, index))
    }).collect();
    candidates.sort_unstable();

    let similar = |left: &(String, String, u64, &PathBuf, usize),
                   right: &(String, String, u64, &PathBuf, usize)| {
        left.0 == right.0 && left.1 == right.1 && left.2.abs_diff(right.2) <= 2
    };
    candidates.iter().enumerate().filter_map(|(index, candidate)| {
        let has_previous = index > 0 && similar(&candidates[index - 1], candidate);
        let has_next = candidates.get(index + 1).is_some_and(|next| similar(candidate, next));
        (has_previous || has_next).then_some(candidate.4)
    }).collect()
}

pub const TAG_FIELD_NAMES: [&str; 6] = ["Title", "Artist", "Album", "Track #", "Year", "Genre"];
pub const BULK_TAG_FIELD_NAMES: [&str; 5] = ["Artist", "Album", "Track #", "Year", "Genre"];

#[derive(Debug, Clone)]
pub struct LibraryTrack {
    pub path: PathBuf,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<u32>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    pub duration_secs: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryPanel {
    Playlists,
    Tracks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibrarySort {
    #[default]
    Default,   // scan / filesystem order
    Title,
    Artist,    // artist → album → track number
    Album,     // album → track number
    Year,      // year → album
    Duration,
}

impl LibrarySort {
    pub fn label(self) -> &'static str {
        match self {
            LibrarySort::Default  => "Default",
            LibrarySort::Title    => "Title",
            LibrarySort::Artist   => "Artist",
            LibrarySort::Album    => "Album",
            LibrarySort::Year     => "Year",
            LibrarySort::Duration => "Duration",
        }
    }

    pub fn next(self) -> Self {
        match self {
            LibrarySort::Default  => LibrarySort::Title,
            LibrarySort::Title    => LibrarySort::Artist,
            LibrarySort::Artist   => LibrarySort::Album,
            LibrarySort::Album    => LibrarySort::Year,
            LibrarySort::Year     => LibrarySort::Duration,
            LibrarySort::Duration => LibrarySort::Default,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanState {
    Idle,
    Scanning,
    Done,
}

pub struct TagEditorState {
    pub path: PathBuf,
    pub fields: [String; 6],  // Title, Artist, Album, Track, Year, Genre
    pub active_field: usize,
    pub cursor_pos: usize,
    pub dirty: bool,
    pub save_result: Option<Result<(), String>>,
    pub track_list: Vec<PathBuf>,  // visible track paths for next/prev navigation
    pub track_list_idx: usize,
}

pub struct BulkTagEditorState {
    pub paths: Vec<PathBuf>,
    pub fields: [String; 5],  // Artist, Album, Track #, Year, Genre (no title)
    pub active_field: usize,
    pub cursor_pos: usize,
    pub dirty: bool,
    pub save_result: Option<String>,
}

#[derive(Default)]
struct HistoryPlaylistCounts {
    played: usize,
    skipped: usize,
    favorite_genre: usize,
}

pub struct LibraryState {
    pub tracks: Vec<LibraryTrack>,
    pub focused_panel: LibraryPanel,
    pub playlist_index: usize,
    pub track_index: usize,
    pub tag_editor: Option<TagEditorState>,
    pub bulk_tag_editor: Option<BulkTagEditorState>,
    pub selected_tracks: std::collections::HashSet<PathBuf>,
    pub scan_state: ScanState,
    pub pending_scan: Option<Arc<Mutex<Option<Vec<LibraryTrack>>>>>,
    pub sort: LibrarySort,
    duplicates: OnceCell<Vec<usize>>,
    history_playlist_counts: OnceCell<HistoryPlaylistCounts>,
}

impl LibraryState {
    pub fn new() -> Self {
        Self {
            tracks: Vec::new(),
            focused_panel: LibraryPanel::Playlists,
            playlist_index: 0,
            track_index: 0,
            tag_editor: None,
            bulk_tag_editor: None,
            selected_tracks: std::collections::HashSet::new(),
            scan_state: ScanState::Idle,
            pending_scan: None,
            sort: LibrarySort::Default,
            duplicates: OnceCell::new(),
            history_playlist_counts: OnceCell::new(),
        }
    }

    pub fn invalidate_playlist_data(&mut self) {
        self.duplicates.take();
        self.invalidate_history_playlist_counts();
    }

    pub fn invalidate_history_playlist_counts(&mut self) {
        self.history_playlist_counts.take();
    }

    pub fn remove_track(&mut self, path: &Path) {
        self.tracks.retain(|track| track.path != path);
        self.selected_tracks.remove(path);
        self.invalidate_playlist_data();
    }

    pub fn start_scan(&mut self, music_folders: &[String], hidden_tracks: &[PathBuf]) {
        let folders: Vec<PathBuf> = music_folders
            .iter()
            .map(|s| resolve_path(s))
            .filter(|p| p.is_dir())
            .collect();

        if folders.is_empty() {
            self.tracks.clear();
            self.selected_tracks.clear();
            self.pending_scan = None;
            self.invalidate_playlist_data();
            self.track_index = 0;
            self.scan_state = ScanState::Done;
            return;
        }

        self.scan_state = ScanState::Scanning;
        let slot: Arc<Mutex<Option<Vec<LibraryTrack>>>> = Arc::new(Mutex::new(None));
        self.pending_scan = Some(slot.clone());

        let hidden_tracks: HashSet<_> = hidden_tracks.iter().cloned().collect();
        thread::spawn(move || {
            let mut seen = HashSet::new();
            let mut cache = load_cache();
            let mut new_cache: CacheMap = HashMap::new();
            let mut found: Vec<LibraryTrack> = Vec::new();

            for folder in &folders {
                for entry in walkdir::WalkDir::new(folder)
                    .follow_links(false)
                    .into_iter()
                    .filter_entry(|e| !e.file_name().to_string_lossy().starts_with('.'))
                    .flatten()
                {
                    let path = entry.path();
                    if !path.is_file() || !matches_audio_extension(path) {
                        continue;
                    }
                    if hidden_tracks.contains(path) || !seen.insert(path.to_path_buf()) {
                        continue;
                    }
                    let path_buf = path.to_path_buf();
                    let mtime = file_mtime(path);

                    // Use cached entry if the file hasn't changed
                    if let Some(cached) = cache.remove(&path_buf)
                        && cached.mtime == mtime {
                            let cached = fill_cached_title_from_filename(
                                clean_cached_track(cached),
                                &path_buf,
                            );
                            found.push(LibraryTrack {
                                path:         path_buf.clone(),
                                title:        cached.title.clone(),
                                artist:       cached.artist.clone(),
                                album:        cached.album.clone(),
                                track:        cached.track,
                                year:         cached.year,
                                genre:        cached.genre.clone(),
                                duration_secs: cached.duration_secs,
                            });
                            new_cache.insert(path_buf, cached);
                            continue;
                        }

                    // Cache miss or stale — read tags from disk
                    let track = scan_single_track(path_buf.clone());
                    new_cache.insert(path_buf, CachedTrack {
                        mtime,
                        title:        track.title.clone(),
                        artist:       track.artist.clone(),
                        album:        track.album.clone(),
                        track:        track.track,
                        year:         track.year,
                        genre:        track.genre.clone(),
                        duration_secs: track.duration_secs,
                    });
                    found.push(track);
                }
            }

            save_cache(&new_cache);

            found.sort_unstable_by(|a, b| {
                a.artist.as_deref().unwrap_or("").to_lowercase()
                    .cmp(&b.artist.as_deref().unwrap_or("").to_lowercase())
                    .then_with(|| {
                        a.album.as_deref().unwrap_or("").to_lowercase()
                            .cmp(&b.album.as_deref().unwrap_or("").to_lowercase())
                    })
                    .then_with(|| a.track.unwrap_or(u32::MAX).cmp(&b.track.unwrap_or(u32::MAX)))
                    .then_with(|| {
                        a.title.as_deref().unwrap_or("").to_lowercase()
                            .cmp(&b.title.as_deref().unwrap_or("").to_lowercase())
                    })
            });
            *slot.lock().unwrap() = Some(found);
        });
    }

    pub fn poll_scan(&mut self, collections: &Collections, query: &str, stats: &ListenStats) -> bool {
        let result = self
            .pending_scan
            .as_ref()
            .and_then(|slot| slot.lock().unwrap().take());
        if let Some(tracks) = result {
            let previous_paths = self.visible_track_paths(collections, query, stats);
            self.tracks = tracks;
            self.invalidate_playlist_data();
            self.scan_state = ScanState::Done;
            self.pending_scan = None;
            self.restore_track_index(&previous_paths, collections, query, stats);
            true
        } else {
            false
        }
    }

    // Returns "All Tracks" at index 0, then user playlists, then smart playlists.
    pub fn playlist_names(collections: &Collections) -> Vec<String> {
        let mut names: Vec<String> = collections.collections.keys().cloned().collect();
        names.sort_by_key(|a| a.to_lowercase());
        let mut result = vec!["All Tracks".to_string()];
        result.extend(names);
        for smart in SMART_PLAYLISTS {
            result.push(smart.to_string());
        }
        result
    }

    pub fn smart_playlist_name(index: usize, collections: &Collections) -> Option<&'static str> {
        index.checked_sub(1 + collections.collections.len())
            .and_then(|index| SMART_PLAYLISTS.get(index).copied())
    }

    pub fn smart_playlist_count(&self, name: &str, stats: &ListenStats) -> Option<usize> {
        match name {
            "Most Played" | "Top 100" | "Most Skipped" | "Favorite Genre" => {
                let counts = self.history_playlist_counts.get_or_init(|| {
                    let favorite = favorite_genre(stats, &self.tracks);
                    let mut counts = HistoryPlaylistCounts::default();
                    for track in &self.tracks {
                        if let Some(history) = stats.tracks.get(&track.path) {
                            counts.played += usize::from(history.play_count > 0);
                            counts.skipped += usize::from(history.skip_count > 0);
                        }
                        if let (Some(genre), Some(favorite)) = (track.genre.as_deref(), favorite.as_deref()) {
                            counts.favorite_genre += usize::from(genre.eq_ignore_ascii_case(favorite));
                        }
                    }
                    counts
                });
                Some(match name {
                    "Most Played" => counts.played,
                    "Top 100" => counts.played.min(100),
                    "Most Skipped" => counts.skipped,
                    _ => counts.favorite_genre,
                })
            }
            "By Artist" | "By Album" => Some(self.tracks.len()),
            DUPLICATED_PLAYLIST => Some(self.duplicates.get_or_init(|| duplicate_track_indices(&self.tracks)).len()),
            _ => None,
        }
    }

    // Returns tracks visible in the tracks pane, filtered by playlist and query.
    // Pass an empty string for query when no filter is active.
    pub fn visible_tracks<'a>(&'a self, collections: &'a Collections, query: &str, stats: &ListenStats) -> Vec<&'a LibraryTrack> {
        let names = Self::playlist_names(collections);
        let playlist_name = names.get(self.playlist_index);
        let smart = Self::smart_playlist_name(self.playlist_index, collections);

        let base: Vec<&LibraryTrack> = if self.playlist_index == 0 {
            self.tracks.iter().collect()
        } else if let Some(smart) = smart {
            match smart {
                "Most Played" | "Top 100" => {
                    let limit = if smart == "Top 100" { 100 } else { usize::MAX };
                    let mut result: Vec<&LibraryTrack> = self.tracks.iter()
                        .filter(|t| stats.tracks.get(&t.path).map(|s| s.play_count > 0).unwrap_or(false))
                        .collect();
                    result.sort_by(|a, b| {
                        let pa = stats.tracks.get(&a.path).map(|s| s.play_count).unwrap_or(0);
                        let pb = stats.tracks.get(&b.path).map(|s| s.play_count).unwrap_or(0);
                        pb.cmp(&pa)
                    });
                    result.truncate(limit);
                    result
                }
                "Most Skipped" => {
                    let mut result: Vec<&LibraryTrack> = self.tracks.iter()
                        .filter(|t| stats.tracks.get(&t.path).map(|s| s.skip_count > 0).unwrap_or(false))
                        .collect();
                    result.sort_by(|a, b| {
                        let sa = stats.tracks.get(&a.path).map(|s| s.skip_count).unwrap_or(0);
                        let sb = stats.tracks.get(&b.path).map(|s| s.skip_count).unwrap_or(0);
                        sb.cmp(&sa)
                    });
                    result
                }
                "Favorite Genre" => {
                    if let Some(fav) = favorite_genre(stats, &self.tracks) {
                        self.tracks.iter()
                            .filter(|t| t.genre.as_deref().map(|g| g.eq_ignore_ascii_case(&fav)).unwrap_or(false))
                            .collect()
                    } else {
                        Vec::new()
                    }
                }
                "By Artist" => {
                    let mut result: Vec<&LibraryTrack> = self.tracks.iter().collect();
                    result.sort_by_cached_key(|t| (t.artist.as_deref().unwrap_or("").to_lowercase(),
                        t.album.as_deref().unwrap_or("").to_lowercase(), t.track.unwrap_or(u32::MAX)));
                    result
                }
                "By Album" => {
                    let mut result: Vec<&LibraryTrack> = self.tracks.iter().collect();
                    result.sort_by_cached_key(|t| (t.album.as_deref().unwrap_or("").to_lowercase(), t.track.unwrap_or(u32::MAX)));
                    result
                }
                DUPLICATED_PLAYLIST => self.duplicates.get_or_init(|| duplicate_track_indices(&self.tracks))
                    .iter().map(|&index| &self.tracks[index]).collect(),
                _ => Vec::new(),
            }
        } else if let Some(paths) = playlist_name.and_then(|name| collections.collections.get(name)) {
            let path_set: HashSet<&PathBuf> = paths.iter().collect();
            self.tracks.iter().filter(|t| path_set.contains(&t.path)).collect()
        } else {
            Vec::new()
        };

        let mut result = if query.is_empty() {
            base
        } else {
            let q = query.to_lowercase();
            base.into_iter()
                .filter(|t| {
                    let title = t.title.as_deref().unwrap_or("").to_lowercase();
                    let artist = t.artist.as_deref().unwrap_or("").to_lowercase();
                    let album = t.album.as_deref().unwrap_or("").to_lowercase();
                    let fname = t.path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_lowercase())
                        .unwrap_or_default();
                    title.contains(&q)
                        || artist.contains(&q)
                        || album.contains(&q)
                        || fname.contains(&q)
                })
                .collect()
        };

        // Apply user sort; skip for smart playlists that own their sort order
        let keep_smart_sort = matches!(
            smart,
            Some("Most Played" | "Top 100" | "Most Skipped" | DUPLICATED_PLAYLIST)
        );
        if !keep_smart_sort && self.sort != LibrarySort::Default {
            let key = |s: Option<&str>| s.map(|v| v.to_lowercase()).unwrap_or_else(|| "\u{FFFF}".to_string());
            match self.sort {
                LibrarySort::Title => result.sort_by_cached_key(|t| (key(t.title.as_deref()), key(t.artist.as_deref()), t.track.unwrap_or(u32::MAX))),
                LibrarySort::Artist => result.sort_by_cached_key(|t| (key(t.artist.as_deref()), key(t.album.as_deref()), t.track.unwrap_or(u32::MAX))),
                LibrarySort::Album => result.sort_by_cached_key(|t| (key(t.album.as_deref()), t.track.unwrap_or(u32::MAX))),
                LibrarySort::Year => result.sort_by_cached_key(|t| (t.year.unwrap_or(u32::MAX), key(t.album.as_deref()), t.track.unwrap_or(u32::MAX))),
                LibrarySort::Duration => result.sort_by_key(|t| t.duration_secs.unwrap_or(u64::MAX)),
                LibrarySort::Default => {}
            }
        }

        result
    }

    pub fn visible_track_paths(&self, collections: &Collections, query: &str, stats: &ListenStats) -> Vec<PathBuf> {
        self.visible_tracks(collections, query, stats)
            .into_iter().map(|track| track.path.clone()).collect()
    }

    pub fn restore_track_index(&mut self, previous_paths: &[PathBuf], collections: &Collections, query: &str, stats: &ListenStats) {
        let visible = self.visible_tracks(collections, query, stats);
        let index = self.track_index.min(previous_paths.len());
        let matching_index = previous_paths.get(index)
            .and_then(|path| visible.iter().position(|track| &track.path == path));

        self.track_index = matching_index.unwrap_or_else(|| {
            let indices: HashMap<_, _> = visible.iter().enumerate()
                .map(|(index, track)| (track.path.as_path(), index))
                .collect();
            previous_paths[index..].iter().chain(previous_paths[..index].iter().rev())
                .find_map(|path| indices.get(path.as_path()).copied())
                .unwrap_or_else(|| index.min(visible.len().saturating_sub(1)))
        });
    }

    pub fn clamp_track_index(&mut self, collections: &Collections, query: &str, stats: &ListenStats) {
        let len = self.visible_tracks(collections, query, stats).len();
        if len == 0 {
            self.track_index = 0;
        } else if self.track_index >= len {
            self.track_index = len - 1;
        }
    }

    pub fn clamp_playlist_index(&mut self, collections: &Collections) {
        let len = Self::playlist_names(collections).len();
        if len == 0 {
            self.playlist_index = 0;
        } else if self.playlist_index >= len {
            self.playlist_index = len - 1;
        }
    }
}

pub fn favorite_genre(stats: &ListenStats, tracks: &[LibraryTrack]) -> Option<String> {
    let mut genre_secs: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for track in tracks {
        if let Some(genre) = &track.genre {
            let secs = stats.tracks.get(&track.path).map(|s| s.total_listen_secs).unwrap_or(0);
            if secs > 0 {
                *genre_secs.entry(genre.clone()).or_default() += secs;
            }
        }
    }
    genre_secs.into_iter()
        .max_by(|(genre_a, secs_a), (genre_b, secs_b)| secs_a.cmp(secs_b).then_with(|| genre_b.cmp(genre_a)))
        .map(|(genre, _)| genre)
}

fn scan_single_track(path: PathBuf) -> LibraryTrack {
    let mut track = LibraryTrack {
        path: path.clone(),
        title: None,
        artist: None,
        album: None,
        track: None,
        year: None,
        genre: None,
        duration_secs: None,
    };

    if let Ok(tagged_file) = Probe::open(&path).and_then(|p| p.read()) {
        if let Some(tag) = tagged_file.primary_tag().or(tagged_file.first_tag()) {
            track.title = clean_tag_text(tag.title().as_deref());
            track.artist = clean_tag_text(tag.artist().as_deref());
            track.album = clean_tag_text(tag.album().as_deref());
            track.genre = clean_tag_text(tag.genre().as_deref());
            track.track = tag.track();
            track.year = tag.year();
        }
        let dur = tagged_file.properties().duration().as_secs();
        if dur > 0 {
            track.duration_secs = Some(dur);
        }
    }

    if track.title.is_none() {
        track.title = title_from_filename(&path);
    }

    track
}

fn clean_tag_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn clean_cached_track(mut track: CachedTrack) -> CachedTrack {
    track.title = clean_owned_tag_text(track.title);
    track.artist = clean_owned_tag_text(track.artist);
    track.album = clean_owned_tag_text(track.album);
    track.genre = clean_owned_tag_text(track.genre);
    track
}

fn fill_cached_title_from_filename(mut track: CachedTrack, path: &Path) -> CachedTrack {
    if track.title.is_none() {
        track.title = title_from_filename(path);
    }
    track
}

fn title_from_filename(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn clean_owned_tag_text(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == s.len() {
            Some(s)
        } else {
            Some(trimmed.to_string())
        }
    })
}

pub fn write_tags(editor: &mut TagEditorState) {
    let result = (|| -> anyhow::Result<()> {
        // read_properties(false) skips MPEG audio-frame scanning, which is what
        // causes "File contains an invalid frame" on files with a malformed sync header.
        // We only need tags here, not bitrate/sample-rate.
        let parse_opts = ParseOptions::new()
            .parsing_mode(ParsingMode::BestAttempt)
            .read_properties(false);
        let mut tagged_file = Probe::open(&editor.path)
            .map_err(|e| anyhow::anyhow!("Cannot open: {}", e))?
            .options(parse_opts)
            .read()
            .map_err(|e| anyhow::anyhow!("Cannot read: {}", e))?;

        // If no tag exists, insert one appropriate for the file type.
        let has_tag = tagged_file.primary_tag().is_some() || tagged_file.first_tag().is_some();
        if !has_tag {
            let tag_type = tagged_file.file_type().primary_tag_type();
            tagged_file.insert_tag(lofty::tag::Tag::new(tag_type));
        }

        let modified = 'edit: {
            if let Some(tag) = tagged_file.primary_tag_mut() {
                apply_tag_fields(tag, editor);
                break 'edit true;
            }
            if let Some(tag) = tagged_file.first_tag_mut() {
                apply_tag_fields(tag, editor);
                break 'edit true;
            }
            false
        };

        if !modified {
            return Err(anyhow::anyhow!("No writable tag found in file"));
        }

        // lofty's Tag::save_to re-probes the file via content detection to confirm the
        // format before writing. For malformed MPEG files where the sync frame is corrupt,
        // this content probe fails even though the extension is .mp3. Fall back to writing
        // the ID3v2 tag directly — serialised with dump_to (no probing) — for this case.
        if let Err(save_err) = tagged_file.save_to_path(&editor.path, WriteOptions::default()) {
            let is_probe_failure = {
                let s = save_err.to_string();
                s.contains("does not support") || s.contains("No format could be determined")
            };
            let is_mpeg = matches!(FileType::from_path(&editor.path), Some(FileType::Mpeg));
            if is_probe_failure && is_mpeg {
                write_id3v2_direct(&tagged_file, &editor.path)?;
            } else {
                return Err(anyhow::anyhow!("Cannot save: {}", save_err));
            }
        }

        Ok(())
    })();

    editor.save_result = Some(result.map_err(|e| e.to_string()));
    editor.dirty = false;
}

// Applies non-empty bulk fields to a single path. Empty fields are skipped.
pub fn write_bulk_tag_to_path(path: &Path, fields: &[String; 5]) -> anyhow::Result<()> {
    let parse_opts = ParseOptions::new()
        .parsing_mode(ParsingMode::BestAttempt)
        .read_properties(false);
    let mut tagged_file = Probe::open(path)
        .map_err(|e| anyhow::anyhow!("Cannot open: {}", e))?
        .options(parse_opts)
        .read()
        .map_err(|e| anyhow::anyhow!("Cannot read: {}", e))?;

    let has_tag = tagged_file.primary_tag().is_some() || tagged_file.first_tag().is_some();
    if !has_tag {
        let tag_type = tagged_file.file_type().primary_tag_type();
        tagged_file.insert_tag(lofty::tag::Tag::new(tag_type));
    }

    let modified = 'edit: {
        if let Some(tag) = tagged_file.primary_tag_mut() {
            apply_bulk_fields(tag, fields);
            break 'edit true;
        }
        if let Some(tag) = tagged_file.first_tag_mut() {
            apply_bulk_fields(tag, fields);
            break 'edit true;
        }
        false
    };

    if !modified {
        return Err(anyhow::anyhow!("No writable tag found in file"));
    }

    if let Err(save_err) = tagged_file.save_to_path(path, WriteOptions::default()) {
        let is_probe_failure = {
            let s = save_err.to_string();
            s.contains("does not support") || s.contains("No format could be determined")
        };
        let is_mpeg = matches!(FileType::from_path(path), Some(FileType::Mpeg));
        if is_probe_failure && is_mpeg {
            write_id3v2_direct(&tagged_file, path)?;
        } else {
            return Err(anyhow::anyhow!("Cannot save: {}", save_err));
        }
    }

    Ok(())
}

fn apply_bulk_fields(tag: &mut lofty::tag::Tag, fields: &[String; 5]) {
    if !fields[0].is_empty() { tag.set_artist(fields[0].clone()); }
    if !fields[1].is_empty() { tag.set_album(fields[1].clone()); }
    if !fields[2].is_empty()
        && let Ok(n) = fields[2].parse::<u32>() { tag.set_track(n); }
    if !fields[3].is_empty()
        && let Ok(y) = fields[3].parse::<u32>() { tag.set_year(y); }
    if !fields[4].is_empty() { tag.set_genre(fields[4].clone()); }
}

// Writes an ID3v2 tag to an MPEG file without going through lofty's save path,
// which re-probes file content and fails on malformed MPEG sync frames.
// Serialises the tag with dump_to (probe-free), then splices it in place of any
// existing ID3v2 header at the start of the file.
fn write_id3v2_direct(
    tagged_file: &lofty::file::TaggedFile,
    path: &Path,
) -> anyhow::Result<()> {
    use std::io::{Read, Write, Seek, SeekFrom};
    use std::fs::OpenOptions;

    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())
        .ok_or_else(|| anyhow::anyhow!("No tag found for direct write"))?;

    if tag.tag_type() != TagType::Id3v2 {
        return Err(anyhow::anyhow!(
            "Direct write only supports ID3v2, got {:?}",
            tag.tag_type()
        ));
    }

    // Serialise without touching the file (no probe, no format check)
    let mut tag_bytes: Vec<u8> = Vec::new();
    tag.dump_to(&mut tag_bytes, WriteOptions::default())
        .map_err(|e| anyhow::anyhow!("Cannot serialise tag: {}", e))?;

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| anyhow::anyhow!("Cannot open for write: {}", e))?;

    // Measure the existing ID3v2 block so we can skip past it
    let mut hdr = [0u8; 10];
    let n = file.read(&mut hdr).unwrap_or(0);
    let skip: u64 = if n >= 10 && &hdr[..3] == b"ID3" {
        // Size is a 28-bit syncsafe integer stored across bytes 6-9
        let content = ((hdr[6] as u32) << 21)
            | ((hdr[7] as u32) << 14)
            | ((hdr[8] as u32) << 7)
            | (hdr[9] as u32);
        // Bit 4 of the flags byte (hdr[5]) signals an appended footer (10 bytes)
        let footer = if hdr[5] & 0x10 != 0 { 10u32 } else { 0 };
        (10 + content + footer) as u64
    } else {
        0
    };

    file.seek(SeekFrom::Start(skip))
        .map_err(|e| anyhow::anyhow!("Cannot seek: {}", e))?;

    let mut audio: Vec<u8> = Vec::new();
    file.read_to_end(&mut audio)
        .map_err(|e| anyhow::anyhow!("Cannot read audio data: {}", e))?;

    file.seek(SeekFrom::Start(0))
        .map_err(|e| anyhow::anyhow!("Cannot seek to start: {}", e))?;
    file.set_len(0)
        .map_err(|e| anyhow::anyhow!("Cannot truncate: {}", e))?;
    file.write_all(&tag_bytes)
        .map_err(|e| anyhow::anyhow!("Cannot write tag: {}", e))?;
    file.write_all(&audio)
        .map_err(|e| anyhow::anyhow!("Cannot write audio: {}", e))?;

    Ok(())
}

/// Starts a filesystem watcher on all configured music folders.
/// Sends `Event::LibraryChanged` on the event channel when any file changes.
/// Returns the watcher handle — drop it to stop watching.
pub fn start_library_watcher(
    music_folders: &[String],
    tx: std::sync::mpsc::Sender<Event>,
) -> Option<RecommendedWatcher> {
    let folders: Vec<PathBuf> = music_folders
        .iter()
        .map(|s| resolve_path(s))
        .filter(|p| p.is_dir())
        .collect();

    if folders.is_empty() {
        return None;
    }

    let mut watcher = RecommendedWatcher::new(
        move |result: notify::Result<notify::Event>| {
            if let Ok(event) = result {
                use notify::EventKind::*;
                if matches!(event.kind, Any | Create(_) | Modify(_) | Remove(_))
                    && !event.paths.is_empty()
                {
                    let _ = tx.send(Event::LibraryChanged);
                }
            }
        },
        NotifyConfig::default(),
    )
    .ok()?;

    for folder in &folders {
        let _ = watcher.watch(folder, RecursiveMode::Recursive);
    }

    Some(watcher)
}

fn apply_tag_fields(tag: &mut lofty::tag::Tag, editor: &TagEditorState) {
    let title = &editor.fields[0];
    let artist = &editor.fields[1];
    let album = &editor.fields[2];
    let track_str = &editor.fields[3];
    let year_str = &editor.fields[4];
    let genre = &editor.fields[5];

    if title.is_empty() {
        tag.remove_title();
    } else {
        tag.set_title(title.clone());
    }
    if artist.is_empty() {
        tag.remove_artist();
    } else {
        tag.set_artist(artist.clone());
    }
    if album.is_empty() {
        tag.remove_album();
    } else {
        tag.set_album(album.clone());
    }
    if genre.is_empty() {
        tag.remove_genre();
    } else {
        tag.set_genre(genre.clone());
    }
    if track_str.is_empty() {
        tag.remove_track();
    } else if let Ok(n) = track_str.parse::<u32>() {
        tag.set_track(n);
    }
    if year_str.is_empty() {
        tag.remove_year();
    } else if let Ok(n) = year_str.parse::<u32>() {
        tag.set_year(n);
    }
}

#[cfg(test)]
mod sorting_tests {
    use super::*;
    #[test]
    fn smart_playlist_counts_match_unfiltered_membership() {
        let mut library = LibraryState::new();
        let mut stats = ListenStats::default();
        for index in 0..102 {
            let path = PathBuf::from(format!("{index}.mp3"));
            if index < 101 {
                stats.record_play(&path, 10);
            }
            library.tracks.push(LibraryTrack {
                path,
                title: Some(format!("Track {index}")),
                artist: None,
                album: None,
                track: None,
                year: None,
                genre: Some(if index < 51 { "Rock" } else { "Jazz" }.into()),
                duration_secs: None,
            });
        }
        stats.record_skip(Path::new("101.mp3"), 5);
        stats.record_play(Path::new("outside-library.mp3"), 10);
        let collections = Collections::default();
        for (index, name) in LibraryState::playlist_names(&collections).iter().enumerate().skip(1) {
            library.playlist_index = index;
            let count = library.smart_playlist_count(name, &stats);
            if name == "Stats" {
                assert_eq!(count, None);
            } else {
                assert_eq!(count, Some(library.visible_tracks(&collections, "", &stats).len()), "{name}");
            }
        }
        assert_eq!(library.smart_playlist_count("Top 100", &stats), Some(100));
        assert_eq!(library.smart_playlist_count("Most Skipped", &stats), Some(1));
        stats.record_skip(Path::new("0.mp3"), 5);
        library.invalidate_history_playlist_counts();
        assert_eq!(library.smart_playlist_count("Most Skipped", &stats), Some(2));
        library.remove_track(Path::new("0.mp3"));
        assert_eq!(library.smart_playlist_count("Most Skipped", &stats), Some(1));
    }

    #[test]
    fn duplicates_match_normalized_tags_and_duration_before_filtering() {
        let mut library = LibraryState::new();
        let track = |path: &str, title: &str, artist: &str, duration_secs| LibraryTrack {
            path: path.into(),
            title: Some(title.into()),
            artist: Some(artist.into()),
            album: None,
            track: None,
            year: None,
            genre: None,
            duration_secs,
        };
        library.tracks = vec![
            track("copy.flac", " Night  Drive ", "AN ARTIST", Some(182)),
            track("different filename.mp3", "night drive", "An Artist", Some(180)),
            track("long version.mp3", "night drive", "An Artist", Some(201)),
            track("cover.mp3", "night drive", "Another Artist", Some(180)),
            track("different song.mp3", "New Song", "An Artist", Some(180)),
            track("missing-duration.mp3", "night drive", "An Artist", None),
        ];
        let mut collections = Collections::default();
        collections.collections.insert(DUPLICATED_PLAYLIST.into(), vec!["cover.mp3".into()]);
        let stats = ListenStats::default();
        library.playlist_index = 1;
        assert_eq!(library.visible_tracks(&collections, "", &stats)[0].path, Path::new("cover.mp3"));
        library.playlist_index = LibraryState::playlist_names(&collections).len() - 1;
        library.sort = LibrarySort::Album;
        let paths: Vec<_> = library.visible_tracks(&collections, "", &stats).into_iter()
            .map(|track| track.path.as_path()).collect();
        assert_eq!(paths, [Path::new("different filename.mp3"), Path::new("copy.flac")]);
        assert_eq!(library.visible_tracks(&collections, "copy.flac", &stats).len(), 1);
        library.remove_track(Path::new("copy.flac"));
        assert!(library.visible_tracks(&collections, "", &stats).is_empty());
    }

    #[test]
    fn cached_sort_keys_preserve_case_insensitive_order_and_missing_values() {
        let mut library = LibraryState::new();
        library.tracks = [
            ("a", Some("Zulu"), Some("alpha"), Some("Beta"), Some(2), Some(2020), Some(300)),
            ("b", Some("alpha"), Some("Beta"), Some("alpha"), Some(1), Some(2010), Some(100)),
            ("c", Some("Alpha"), Some("alpha"), Some("Beta"), Some(1), None, None),
            ("d", None, None, None, None, None, Some(0)),
        ].into_iter().map(|(path, title, artist, album, track, year, duration_secs)| LibraryTrack {
            path: path.into(), title: title.map(str::to_owned), artist: artist.map(str::to_owned), album: album.map(str::to_owned),
            track, year, duration_secs, genre: None,
        }).collect();
        let collections = Collections::default();
        let stats = ListenStats::default();
        for (sort, expected) in [
            (LibrarySort::Default, ["a", "b", "c", "d"]), (LibrarySort::Title, ["c", "b", "a", "d"]),
            (LibrarySort::Artist, ["c", "a", "b", "d"]), (LibrarySort::Album, ["b", "c", "a", "d"]),
            (LibrarySort::Year, ["b", "a", "c", "d"]), (LibrarySort::Duration, ["d", "b", "a", "c"]),
        ] {
            library.sort = sort;
            let paths: Vec<_> = library.visible_tracks(&collections, "", &stats).iter().map(|t| t.path.to_string_lossy().into_owned()).collect();
            assert_eq!(paths, expected, "{sort:?}");
        }
        library.sort = LibrarySort::Default;
        for (name, expected) in [("By Artist", ["d", "c", "a", "b"]), ("By Album", ["d", "b", "c", "a"])] {
            library.playlist_index = LibraryState::playlist_names(&collections).iter().position(|n| n == name).unwrap();
            let paths: Vec<_> = library.visible_tracks(&collections, "", &stats).iter().map(|t| t.path.to_string_lossy().into_owned()).collect();
            assert_eq!(paths, expected, "{name}");
        }
    }
}
