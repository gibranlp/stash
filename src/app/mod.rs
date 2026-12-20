use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crate::audio::AudioEngine;
use crate::browser::{BrowserState, PaneType};
use crate::collections::Collections;
use crate::config::{AppConfig, resolve_path};
use crate::discord::DiscordPresence;
use crate::events::Event;
use crate::library::{LibraryState, LibraryPanel, LibraryTrack, ScanState, TagEditorState, BulkTagEditorState, write_tags, write_bulk_tag_to_path, DUPLICATED_PLAYLIST, start_library_watcher};
use crate::models::{PlaybackStatus, RepeatMode, VisualizerMode};
use crate::queue::PlaybackQueue;
use crate::radio::STATIONS;
use crate::search::{SearchState, matches_audio_extension, matches_image_extension, matches_text_extension};
use crate::stats::{ListenStats, StatsTracking, unix_ts_secs};
use crate::healer::{HealerState, HealerScreen, HealScanState, HealLookupState, HealStatus};
use crate::healer::backup::BackupStore;
use crate::healer::pipeline;
use crate::healer::musicbrainz;
use crate::healer::fingerprint;
use ratatui::widgets::ListState;
use lofty::prelude::*;
use lofty::probe::Probe;
use notify::RecommendedWatcher;

use crate::preview::{PreviewLoader, LatestLoader, GraphicsRequest, GraphicsProtocol};

#[cfg(target_os = "linux")]
pub const LIBRARY_REMOVE_FILE_ACTION: &str = "[t] Move file to Trash";
#[cfg(not(target_os = "linux"))]
pub const LIBRARY_REMOVE_FILE_ACTION: &str = "[t] Permanently delete file";

#[cfg(target_os = "linux")]
const LIBRARY_FILE_REMOVED: &str = "File moved to Trash";
#[cfg(not(target_os = "linux"))]
const LIBRARY_FILE_REMOVED: &str = "File permanently deleted";

fn trash_library_file(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(std::fs::symlink_metadata(path)?.is_file(), "The path is no longer a regular file");

    #[cfg(target_os = "linux")]
    {
        let output = std::process::Command::new("gio").args(["trash", "--"]).arg(path).output()?;
        anyhow::ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr).trim());
    }

    #[cfg(not(target_os = "linux"))]
    std::fs::remove_file(path)?;

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppScreen {
    Browser,
    Queue,
    Radio,
    Podcasts,
    Library,
    Healer,
}

impl AppScreen {
    pub const TABS: [(char, &'static str, Self); 6] = [
        ('1', "Browser", Self::Browser), ('2', "Player", Self::Queue),
        ('3', "Radio", Self::Radio), ('4', "Podcasts", Self::Podcasts),
        ('5', "Library", Self::Library), ('6', "Healer", Self::Healer),
    ];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictAction {
    Replace,
    Skip,
    ReplaceAll,
    SkipAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestBrowserFocus {
    Quick,
    Dirs,
}

#[derive(Clone)]
pub enum QuickTarget {
    Directory(PathBuf),
    Phone(String),
}

pub struct DestBrowserState {
    pub current_dir: PathBuf,
    pub dirs: Vec<PathBuf>,
    pub dir_index: usize,
    pub dir_scroll: usize,
    pub first_dir_index: usize,
    pub folder_error: Option<String>,
    pub quick_paths: Vec<(String, QuickTarget)>,
    phone_scan: Option<std::sync::mpsc::Receiver<Vec<crate::mtp::Phone>>>,
    phone_mount: Option<std::sync::mpsc::Receiver<Result<PathBuf, String>>>,
    pub phone_status: Option<String>,
    pub quick_index: usize,
    pub focus: DestBrowserFocus,
    pub is_move: bool,
    pub loading: bool,
    pub pending_dirs: Option<Arc<Mutex<Option<Vec<PathBuf>>>>>,
}

impl DestBrowserState {
    pub fn new(
        start_dir: PathBuf,
        quick_paths: Vec<(String, PathBuf)>,
        is_move: bool,
        allow_create_folder: bool,
    ) -> Self {
        let phone_scan = if cfg!(target_os = "linux") {
            let (tx, rx) = std::sync::mpsc::channel();
            thread::spawn(move || { let _ = tx.send(crate::mtp::discover()); });
            Some(rx)
        } else {
            None
        };
        Self {
            current_dir: start_dir,
            dirs: Vec::new(),
            dir_index: 0,
            dir_scroll: 0,
            first_dir_index: 1 + usize::from(allow_create_folder),
            folder_error: None,
            quick_paths: quick_paths.into_iter()
                .map(|(label, path)| (label, QuickTarget::Directory(path)))
                .collect(),
            phone_scan,
            phone_mount: None,
            phone_status: None,
            quick_index: 0,
            focus: DestBrowserFocus::Quick,
            is_move,
            loading: false,
            pending_dirs: None,
        }
    }

    fn poll_phones(&mut self) {
        if let Some(phones) = self.phone_scan.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.phone_scan = None;
            for phone in phones {
                if let Some(path) = crate::mtp::mounted_phone(&phone.uri) {
                    if let Some((label, _)) = self.quick_paths.iter_mut().find(|(_, target)| {
                        matches!(target, QuickTarget::Directory(existing) if *existing == path)
                    }) {
                        *label = phone.name;
                    } else {
                        self.quick_paths.push((phone.name, QuickTarget::Directory(path)));
                    }
                } else {
                    self.quick_paths.push((phone.name, QuickTarget::Phone(phone.uri)));
                }
            }
        }
        if let Some(result) = self.phone_mount.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.phone_mount = None;
            match result {
                Ok(path) => {
                    self.quick_paths[self.quick_index].1 = QuickTarget::Directory(path.clone());
                    self.phone_status = None;
                    self.navigate_to(path);
                    self.focus = DestBrowserFocus::Dirs;
                }
                Err(error) => self.phone_status = Some(error),
            }
        }
    }

    fn list_dirs(path: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir()
                    && let Some(name) = p.file_name().and_then(|n| n.to_str())
                        && !name.starts_with('.') {
                            dirs.push(p);
                        }
            }
        }
        crate::sorting::sort_paths(&mut dirs);
        dirs
    }

    // Navega a un directorio en background para no trancar el hilo principal
    pub fn navigate_to(&mut self, dir: PathBuf) {
        self.current_dir = dir.clone();
        self.dir_index = self.first_dir_index;
        self.dirs.clear();
        self.dir_scroll = 0;
        self.loading = true;
        let slot: Arc<Mutex<Option<Vec<PathBuf>>>> = Arc::new(Mutex::new(None));
        self.pending_dirs = Some(slot.clone());
        thread::spawn(move || {
            let result = Self::list_dirs(&dir);
            *slot.lock().unwrap() = Some(result);
        });
    }

    // Jala el resultado del hilo de carga; regresa true si ya llegaron los directorios
    pub fn poll_pending(&mut self) -> bool {
        let result = self.pending_dirs.as_ref().and_then(|slot| {
            slot.lock().unwrap().take()
        });
        if let Some(dirs) = result {
            self.dirs = dirs;
            self.loading = false;
            self.pending_dirs = None;
            if self.dirs.is_empty() && self.dir_index >= self.first_dir_index {
                self.dir_index = 0;
            }
            self.dir_index = self.dir_index.min(self.last_dir_index());
            true
        } else {
            false
        }
    }

    pub fn enter_highlighted(&mut self) {
        if self.dir_index >= self.first_dir_index
            && let Some(target) = self.dirs.get(self.dir_index - self.first_dir_index)
        {
            self.navigate_to(target.clone());
        }
    }

    fn last_dir_index(&self) -> usize {
        self.first_dir_index + self.dirs.len() - 1
    }

    pub fn go_up(&mut self) {
        if let Some(parent) = self.current_dir.parent().map(|p| p.to_path_buf()) {
            let old_dir = self.current_dir.clone();
            self.navigate_to(parent.clone());
            let _ = old_dir;
        }
    }

    pub fn move_up(&mut self) {
        if self.dir_index > 0 {
            self.dir_index -= 1;
        }
        self.clamp_scroll(10);
    }

    pub fn move_down(&mut self) {
        if self.dir_index < self.last_dir_index() {
            self.dir_index += 1;
        }
        self.clamp_scroll(10);
    }

    pub fn clamp_scroll(&mut self, visible: usize) {
        if self.dir_index < self.dir_scroll {
            self.dir_scroll = self.dir_index;
        } else if self.dir_index >= self.dir_scroll + visible {
            self.dir_scroll = self.dir_index + 1 - visible;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Equalizer,
    SaveEqualizerPreset,
    Normal,
    Search,
    CreateCollection,
    AddToCollectionList,
    CopyPath,
    Sync,
    SyncProfileName,
    SyncProfileSource,
    SyncProfileDelete,
    MovePath,
    ConfirmDelete,
    RemoveLibraryTrack,
    Rename,
    CreateFolder,
    TagEdit,
    BulkTagEdit,
    ConfirmDeletePlaylist,
    ManageMusicFolders,
    AddMusicFolder,
    ConfirmUpdate,
    ConvertAudio,
    FullscreenVisualizer,
}

pub(crate) enum SyncDialog {
    Planning(std::sync::mpsc::Receiver<anyhow::Result<crate::sync::Plan>>),
    Preview(crate::sync::Plan),
    Transferring(std::sync::mpsc::Receiver<SyncUpdate>, String),
    Result(String),
}

pub(crate) enum SyncUpdate {
    Progress(String),
    Finished(anyhow::Result<()>),
}

#[derive(Default)]
pub struct AudioConversion {
    pub paths: Vec<PathBuf>,
    pub settings: crate::conversion::Settings,
    pub field: usize,
    pub confirm_replace: bool,
    pub current: String,
    pub completed: usize,
    pub succeeded: usize,
    pub errors: Vec<String>,
    pub error_index: usize,
    pub finished: bool,
    worker: Option<std::sync::mpsc::Receiver<crate::conversion::Update>>,
}

impl AudioConversion {
    pub fn running(&self) -> bool {
        self.worker.is_some()
    }
}

#[derive(Debug, Clone, Default)]
struct TransferRate {
    sample: Option<(std::time::Instant, u64)>,
    bytes_per_second: Option<f64>,
}

impl TransferRate {
    fn update(&mut self, now: std::time::Instant, bytes: u64, paused: bool) {
        if paused {
            self.sample = None;
            return;
        }
        let Some((last_sample, last_bytes)) = self.sample else {
            self.sample = Some((now, bytes));
            return;
        };
        let elapsed = now.duration_since(last_sample).as_secs_f64();
        if elapsed < 1.0 {
            return;
        }
        let recent_rate = bytes.saturating_sub(last_bytes) as f64 / elapsed;
        self.bytes_per_second = match self.bytes_per_second {
            Some(previous) => Some(previous * 0.65 + recent_rate * 0.35),
            None if recent_rate > 0.0 => Some(recent_rate),
            None => None,
        };
        self.sample = Some((now, bytes));
    }
}

#[derive(Debug, Clone)]
pub struct FileOperationProgress {
    pub op_type: String,
    pub current_file: String,
    pub finalizing_file: bool,
    #[cfg(target_os = "linux")]
    native_cancel: gio::Cancellable,
    pub completed_files: usize,
    pub total_files: usize,
    pub bytes_copied: u64,
    pub total_bytes: u64,
    sizing: bool,
    transfer_rate: TransferRate,
    pub finished: bool,
    pub error: Option<String>,
    pub canceled: bool,
    pub conflict_file: Option<String>,
    pub conflict_src_size: u64,
    pub conflict_dest_size: u64,
    pub conflict_action: Option<ConflictAction>,
    pub replace_all: bool,
    pub skip_all: bool,
}

impl FileOperationProgress {
    pub fn transfer_estimate(&self) -> Option<(u64, u64)> {
        let rate = self.transfer_rate.bytes_per_second?;
        let remaining = self.total_bytes.saturating_sub(self.bytes_copied);
        if self.sizing || self.finished || self.canceled || self.conflict_file.is_some()
            || remaining == 0 || rate < 1.0
        {
            return None;
        }
        Some((rate.round() as u64, (remaining as f64 / rate).ceil() as u64))
    }

    fn prepare_complete(&mut self, total_bytes: u64) {
        self.total_bytes = total_bytes;
        self.sizing = false;
        self.transfer_rate.update(std::time::Instant::now(), 0, false);
    }
}

#[derive(Debug, Clone)]
pub struct BulkTagProgress {
    pub total: usize,
    pub done: usize,
    pub ok_count: usize,
    pub first_error: Option<String>,
    pub succeeded_paths: Vec<PathBuf>,
    pub fields: [String; 5],
    pub finished: bool,
}

pub struct App {
    pub browser: BrowserState,
    pub audio_conversion: AudioConversion,
    pub audio: AudioEngine,
    pub queue: PlaybackQueue,
    pub collections: Collections,
    pub search: SearchState,
    pub screen: AppScreen,
    pub input_mode: InputMode,
    pub input_value: String,
    pub input_cursor: usize,
    pub show_help: bool,
    pub(crate) sync_source: Option<crate::sync::Source>,
    pub(crate) sync_dialog: Option<SyncDialog>,
    pub(crate) sync_scroll: usize,
    pub(crate) sync_hidden: bool,
    pub(crate) sync_description: &'static str,
    pub(crate) sync_cancel: crate::sync::Cancellation,
    pub(crate) sync_profiles: Vec<(String, crate::sync::Profile)>,
    pub(crate) sync_profile_index: usize,
    pub(crate) sync_profile_message: String,
    sync_profile_draft: Option<(String, Option<crate::sync::Profile>)>,
    auto_synced: std::collections::HashSet<String>,
    sync_phone_refresh: bool,
    pub equalizer: crate::equalizer::Settings,
    pub equalizer_band: usize,
    pub equalizer_preset: usize,
    pub equalizer_message: Option<String>,
    pub help_scroll: u16,
    pub should_quit: bool,
    pub selected_add_collection_index: usize,
    pub queue_selected_index: usize,
    pub queue_selected_paths: std::collections::HashSet<PathBuf>,
    pub file_progress: Arc<Mutex<Option<FileOperationProgress>>>,
    pub files_list_state: ListState,
    pub queue_list_state: ListState,
    pub podcasts: crate::podcasts::PodcastState,
    pub radio_selected_index: usize,
    pub radio_list_state: ListState,
    pub radio_favorites_only: bool,
    pub media_controls: Option<souvlaki::MediaControls>,
    pub last_media_status: Option<PlaybackStatus>,
    pub last_media_track: Option<PathBuf>,
    pub last_media_elapsed: u64,
    last_media_metadata: Option<crate::models::AudioMetadata>,
    last_media_cover: Option<PathBuf>,
    last_media_duration: u64,
    pub discord: DiscordPresence,
    pub last_discord_track: Option<PathBuf>,
    pub last_discord_status: Option<PlaybackStatus>,
    last_discord_update: Option<std::time::Instant>,
    pub rename_target: Option<PathBuf>,
    pub last_previewed_file: Option<PathBuf>,
    pub current_image_data: Option<(PathBuf, Arc<image::DynamicImage>)>,
    pub image_graphics: LatestLoader<GraphicsRequest, GraphicsProtocol>,
    pub image_graphics_request: Option<(PathBuf, u16, u16)>,
    pub loading_image: PreviewLoader<image::DynamicImage>,
    pub image_error: Option<String>,
    pub current_image_protocol: Option<(PathBuf, u16, u16, Box<dyn ratatui_image::protocol::ResizeProtocol>)>,
    pub current_image_lines: Option<(PathBuf, u16, u16, Vec<ratatui::text::Line<'static>>)>,
    pub current_cover_path: Option<PathBuf>,
    pub current_cover_data: Option<(PathBuf, Arc<image::DynamicImage>)>,
    pub cover_graphics: LatestLoader<GraphicsRequest, GraphicsProtocol>,
    pub cover_graphics_request: Option<(PathBuf, u16, u16, u16)>,
    pub cover_frame_pending: bool,
    pub cover_next_kitty_id: u8,
    pub vinyl_clock: crate::preview::VinylClock,
    pub loading_cover: PreviewLoader<image::DynamicImage>,
    pub cover_error: Option<String>,
    cover_lookup: PreviewLoader<Option<PathBuf>>,
    cover_track: Option<PathBuf>,
    pub current_cover_protocol: Option<(PathBuf, u16, u16, Box<dyn ratatui_image::protocol::ResizeProtocol>)>,
    pub current_cover_lines: Option<(PathBuf, u16, u16, u16, Vec<ratatui::text::Line<'static>>)>,
    pub last_cover_file: Option<PathBuf>,
    pub text_scroll_offset: usize,
    pub current_text_data: Option<(PathBuf, Vec<String>)>,
    pub loading_text: PreviewLoader<Vec<String>>,
    pub text_error: Option<String>,
    pub lyrics_scroll_offset: usize,
    pub config: AppConfig,
    pub last_operation_dest: String,
    pub picker: Option<ratatui_image::picker::Picker>,
    pub external_drives: Vec<PathBuf>,
    pub mtp_phones: Vec<crate::mtp::Phone>,
    mtp_scan: Option<std::sync::mpsc::Receiver<Vec<crate::mtp::Phone>>>,
    last_mtp_scan: Option<std::time::Instant>,
    pub drive_scan_ticks: u16,
    automount: crate::automount::AutoMounter,
    pub dest_browser: Option<DestBrowserState>,
    pending_mtp_jump: Option<std::sync::mpsc::Receiver<Result<PathBuf, String>>>,
    pub conflict_condvar: Arc<Condvar>,
    pub library: LibraryState,
    pub pending_delete_playlist: Option<String>,
    pub library_pending_add_paths: Vec<PathBuf>,
    pub add_coll_creating: bool, // true = "New playlist" sub-input is active in the popup
    pub update: crate::updater::UpdateSlot,
    last_update_check: std::time::Instant,
    // Version already offered in the update popup this session.
    prompted_update: Option<String>,
    // Set when the user accepts an update; main installs it after the TUI closes.
    pub pending_update: Option<crate::updater::Release>,
    pub manage_folders_index: usize,
    pub pending_library_removal: Option<PathBuf>,
    pub notification: Option<(String, u8)>,  // (message, ticks_remaining at 50ms each)
    pub library_track_list_state: ListState,
    pub bulk_tag_progress: Option<Arc<Mutex<BulkTagProgress>>>,
    pub stats: ListenStats,
    pub stats_tracking: StatsTracking,
    pub healer: HealerState,
    pub healer_backup: BackupStore,
    pub m_hold_start: Option<std::time::Instant>,
    pub m_last_press: Option<std::time::Instant>,
    pub m_hold_path: Option<PathBuf>,
    pub m_select_all_triggered: bool,
    pub m_clear_all_triggered: bool,
    pub library_rescan_after: Option<std::time::Instant>,
    _library_watcher: Option<RecommendedWatcher>,
    pub theme: crate::theme::Theme,
    _theme_watcher: Option<RecommendedWatcher>,
    event_tx: std::sync::mpsc::Sender<Event>,
}

// Decodifica el nombre de display de una ruta MTP tipo gvfs (viene URL-encoded con host=...)
pub fn mtp_display_name(path: &Path) -> String {
    let raw = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let mut decoded = String::new();
    let mut chars = raw.chars().peekable();
    loop {
        match chars.next() {
            None => break,
            Some('%') => {
                let h1 = chars.next();
                let h2 = chars.next();
                if let (Some(h1), Some(h2)) = (h1, h2) {
                    let hex = format!("{}{}", h1, h2);
                    if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                        decoded.push(byte as char);
                    } else {
                        decoded.push('%');
                        decoded.push(h1);
                        decoded.push(h2);
                    }
                }
            }
            Some(c) => decoded.push(c),
        }
    }
    // El nombre legible viene después del ']' en rutas tipo mtp://[usb:001,002]/Nombre
    if let Some(pos) = decoded.find(']') {
        let after = decoded[pos + 1..].trim_start_matches(['/', ',']).trim();
        if !after.is_empty() {
            return after.to_string();
        }
    }
    decoded
}

pub fn scan_external_drives() -> Vec<PathBuf> {
    let mut drives: Vec<PathBuf> = Vec::new();

    #[cfg(target_os = "macos")]
    {
        // On macOS, all volumes (external drives, USB sticks, disk images) mount under /Volumes/.
        // The root system volume shows up as a symlink there — skip it.
        if let Ok(entries) = std::fs::read_dir("/Volumes") {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && !path.is_symlink() && !drives.contains(&path) {
                    drives.push(path);
                }
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(mounts) = std::fs::read_to_string("/proc/mounts") {
            for line in mounts.lines() {
                let mut parts = line.split_whitespace();
                let _device = parts.next();
                let mount_point = match parts.next() {
                    Some(p) => p,
                    None => continue,
                };
                let is_external = mount_point.starts_with("/media/")
                    || mount_point.starts_with("/run/media/")
                    || (mount_point.starts_with("/mnt/") && mount_point.len() > 5);
                if is_external {
                    let path = PathBuf::from(mount_point);
                    if path.is_dir() && !drives.contains(&path) {
                        drives.push(path);
                    }
                }
            }
        }
    }

    drives.sort();
    drives
}

fn toggle_path_selection(selected: &mut std::collections::HashSet<PathBuf>, path: PathBuf) {
    if selected.contains(&path) {
        selected.remove(&path);
    } else {
        selected.insert(path);
    }
}

// Accepts a plain path, ~/path, or a percent-encoded file:// URI.
fn startup_path(arg: &str) -> PathBuf {
    let Some(rest) = arg.strip_prefix("file://") else {
        return resolve_path(arg);
    };
    // Drop an optional host ("file://localhost/...").
    let rest = &rest[rest.find('/').unwrap_or(0)..];
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = rest.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(out))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(&out).into_owned())
    }
}

impl App {
    // Ojo: si estamos corriendo con sudo, hay que abrir el archivo como el usuario original
    // para que la app gráfica aparezca en el entorno correcto
    pub fn open_file_with_default_app(path: &Path) {
        let mut cmd = if let Ok(sudo_user) = std::env::var("SUDO_USER") {
            if !sudo_user.is_empty() {
                let mut c = std::process::Command::new("sudo");
                c.arg("-u").arg(&sudo_user).arg("xdg-open").arg(path);
                for var in &["DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
                    if let Ok(val) = std::env::var(var) {
                        c.env(var, val);
                    }
                }
                c
            } else {
                let mut c = std::process::Command::new("xdg-open");
                c.arg(path);
                c
            }
        } else {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(path);
            c
        };

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // La aplicación externa necesita su propia sesión para seguir abierta al cerrar la terminal de Stash.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        if let Ok(mut child) = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    pub fn new(event_tx: std::sync::mpsc::Sender<Event>, initial_path: Option<PathBuf>, picker: Option<ratatui_image::picker::Picker>) -> Self {
        let config = AppConfig::load();
        let download_art = config.download_album_art;
        let embed_art = config.embed_album_art;

        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        // A file manager ("Open with Stash") hands us a file, possibly as a file:// URI.
        let resolved = initial_path
            .map(|path| startup_path(&path.to_string_lossy()))
            .filter(|path| path.exists())
            .map(|path| std::path::absolute(&path).unwrap_or(path));
        let mut startup_track = None;
        let starting_dir = match resolved {
            Some(path) if path.is_file() => {
                let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(|| cwd.clone());
                if matches_audio_extension(&path) {
                    startup_track = Some(path);
                }
                dir
            }
            Some(path) => path,
            None => cwd,
        };

        let browser = BrowserState::new(starting_dir, config.show_hidden);
        let audio = AudioEngine::new(event_tx.clone(), config.default_volume, config.repeat, config.shuffle, config.visualizer_decay);
        let equalizer = crate::equalizer::Settings::load();
        if !crate::shared_player_client() {
            audio.set_equalizer(equalizer.output_gains());
        }
        let queue = PlaybackQueue::new();
        let collections = Collections::load();
        let search = SearchState::new();

        let discord = DiscordPresence::new(
            config.discord_app_id.unwrap_or(crate::discord::DEFAULT_APP_ID),
        );

        // Inicializa MPRIS para que los controles de media del sistema operativo jalen
        let media_controls = if crate::shared_player_client() { None } else {
            #[cfg(not(target_os = "windows"))]
            let hwnd = None;
            #[cfg(target_os = "windows")]
            let hwnd = None;

            let platform_config = souvlaki::PlatformConfig {
                dbus_name: "stash",
                display_name: "STASH Music Player",
                hwnd,
            };

            match souvlaki::MediaControls::new(platform_config) {
                Ok(mut controls) => {
                    let tx_clone = event_tx.clone();
                    if let Err(e) = controls.attach(move |event| {
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("debug_mpris.log") {
                            use std::io::Write;
                            let _ = writeln!(f, "Received MPRIS event: {:?}", event);
                        }
                        match event {
                            souvlaki::MediaControlEvent::Play => { let _ = tx_clone.send(Event::MediaPlay); }
                            souvlaki::MediaControlEvent::Pause => { let _ = tx_clone.send(Event::MediaPause); }
                            souvlaki::MediaControlEvent::Toggle => { let _ = tx_clone.send(Event::MediaPlayPause); }
                            souvlaki::MediaControlEvent::Next => {
                                let _ = tx_clone.send(Event::MediaNext);
                            }
                            souvlaki::MediaControlEvent::Previous => {
                                let _ = tx_clone.send(Event::MediaPrev);
                            }
                            souvlaki::MediaControlEvent::Seek(direction) => {
                                let _ = tx_clone.send(Event::MediaSeek(direction, std::time::Duration::from_secs(5)));
                            }
                            souvlaki::MediaControlEvent::SeekBy(direction, duration) => {
                                let _ = tx_clone.send(Event::MediaSeek(direction, duration));
                            }
                            souvlaki::MediaControlEvent::SetPosition(position) => {
                                let _ = tx_clone.send(Event::MediaSetPosition(position.0));
                            }
                            _ => {}
                        }
                    }) {
                        let _ = std::fs::write("debug_mpris.log", format!("Attach failed: {:?}", e));
                        None
                    } else {
                        let _ = std::fs::write("debug_mpris.log", "MPRIS successfully initialized and attached.");
                        Some(controls)
                    }
                }
                Err(e) => {
                    let _ = std::fs::write("debug_mpris.log", format!("MPRIS Initialization failed: {:?}", e));
                    None
                }
            }
        };

        let library_watcher = start_library_watcher(&config.music_folders, event_tx.clone());
        let theme = crate::theme::Theme::load();
        let theme_watcher = crate::theme::Theme::start_watcher(event_tx.clone());

        let mut app = Self {
            browser,
            audio_conversion: AudioConversion::default(),
            audio,
            queue,
            collections,
            search,
            screen: AppScreen::Browser,
            input_mode: InputMode::Normal,
            input_value: String::new(),
            input_cursor: 0,
            show_help: false,
            sync_source: None,
            sync_dialog: None,
            sync_scroll: 0,
            sync_hidden: false,
            sync_description: "files between folders",
            sync_cancel: Default::default(),
            sync_profiles: crate::sync::list_profiles().unwrap_or_default(),
            sync_profile_index: 0,
            sync_profile_message: String::new(),
            sync_profile_draft: None,
            auto_synced: Default::default(),
            sync_phone_refresh: false,
            equalizer,
            equalizer_band: 0,
            equalizer_preset: 0,
            equalizer_message: None,
            help_scroll: 0,
            should_quit: false,
            selected_add_collection_index: 0,
            queue_selected_index: 0,
            queue_selected_paths: std::collections::HashSet::new(),
            file_progress: Arc::new(Mutex::new(None)),
            files_list_state: ListState::default(),
            queue_list_state: ListState::default(),
            podcasts: crate::podcasts::PodcastState::new(),
            radio_selected_index: 0,
            radio_list_state: ListState::default(),
            radio_favorites_only: false,
            media_controls,
            last_media_status: None,
            last_media_track: None,
            last_media_elapsed: 0,
            last_media_duration: 0,
            last_media_metadata: None,
            last_media_cover: None,
            discord,
            last_discord_track: None,
            last_discord_status: None,
            last_discord_update: None,
            rename_target: None,
            last_previewed_file: None,
            current_image_data: None,
            loading_image: PreviewLoader::new(|p| crate::preview::load_image(p)),
            image_graphics: LatestLoader::new(crate::preview::prepare_graphics),
            image_graphics_request: None,
            image_error: None,
            current_image_protocol: None,
            current_image_lines: None,
            current_cover_path: None,
            current_cover_data: None,
            loading_cover: PreviewLoader::new(|p| crate::preview::load_image(p)),
            cover_graphics: LatestLoader::new(crate::preview::graphics_encoder()),
            cover_graphics_request: None,
            cover_frame_pending: false,
            cover_next_kitty_id: 2,
            vinyl_clock: crate::preview::VinylClock::default(),
            cover_error: None,
            cover_lookup: PreviewLoader::new(move |path| {
                Ok(crate::artwork::resolve(path, download_art, embed_art))
            }),
            cover_track: None,
            current_cover_protocol: None,
            current_cover_lines: None,
            last_cover_file: None,
            text_scroll_offset: 0,
            current_text_data: None,
            loading_text: PreviewLoader::new(|p| crate::preview::load_text(p)),
            text_error: None,
            lyrics_scroll_offset: 0,
            config,
            last_operation_dest: String::new(),
            picker,
            external_drives: scan_external_drives(),
            mtp_phones: Vec::new(),
            mtp_scan: None,
            last_mtp_scan: None,
            drive_scan_ticks: 0,
            automount: crate::automount::AutoMounter::default(),
            dest_browser: None,
            pending_mtp_jump: None,
            conflict_condvar: Arc::new(Condvar::new()),
            library: LibraryState::new(),
            pending_delete_playlist: None,
            library_pending_add_paths: Vec::new(),
            add_coll_creating: false,
            update: {
                let slot = crate::updater::new_slot();
                crate::updater::spawn_check(slot.clone());
                slot
            },
            last_update_check: std::time::Instant::now(),
            // Don't immediately offer a version that just failed to install.
            prompted_update: std::env::var(crate::updater::FAILED_ENV).ok(),
            pending_update: None,
            manage_folders_index: 0,
            pending_library_removal: None,
            notification: std::env::var(crate::updater::UPDATED_ENV).ok()
                .map(|version| (format!("Updated to {version}"), 200)),
            library_track_list_state: ListState::default(),
            bulk_tag_progress: None,
            stats: ListenStats::load(),
            stats_tracking: StatsTracking::default(),
            healer: HealerState::new(),
            healer_backup: BackupStore::load(),
            m_hold_start: None,
            m_last_press: None,
            m_hold_path: None,
            m_select_all_triggered: false,
            m_clear_all_triggered: false,
            library_rescan_after: None,
            _library_watcher: library_watcher,
            theme,
            _theme_watcher: theme_watcher,
            event_tx,
        };
        if let Some(track) = startup_track {
            app.play_startup_track(track);
        }
        app
    }

    // Plays a file passed on the command line, queueing the rest of its folder
    // the same way pressing Enter on it in the browser would.
    fn play_startup_track(&mut self, track: PathBuf) {
        self.screen = AppScreen::Browser;
        self.search.active = false;
        self.browser.focused_pane = PaneType::Files;
        if let Some(idx) = self.browser.files.iter().position(|f| f.path == track) {
            self.browser.file_index = idx;
            self.activate_item();
        } else {
            self.queue.clear();
            self.queue.add(track.clone());
            self.queue.current_index = Some(0);
            self.audio.play(track);
            self.sync_queue_selection();
        }
    }

    pub fn scan_library(&mut self) {
        self.library.start_scan(&self.config.music_folders, &self.config.hidden_library_tracks);
    }

    pub fn poll_library_scan(&mut self) {
        let query = if self.screen == AppScreen::Library && self.search.active { &self.search.query } else { "" };
        self.library.poll_scan(&self.collections, query, &self.stats);
    }

    pub fn restart_library_watcher(&mut self) {
        self._library_watcher = start_library_watcher(&self.config.music_folders, self.event_tx.clone());
    }

    fn jump_to_external_drives(&mut self) {
        self.external_drives = scan_external_drives();
        if self.external_drives.len() == 1 {
            self.browser.current_dir = self.external_drives[0].clone();
            self.browser.refresh();
            self.browser.file_index = 0;
        } else if !self.external_drives.is_empty() {
            let first = &self.external_drives[0];
            if let Some(parent) = first.parent() {
                self.browser.current_dir = parent.to_path_buf();
                self.browser.refresh();
                self.browser.file_index = 0;
            }
        }
    }

    fn build_quick_paths(&self) -> Vec<(String, PathBuf)> {
        let mut paths: Vec<(String, PathBuf)> = Vec::new();
        for drive in scan_external_drives() {
            let name = drive
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| drive.to_string_lossy().into_owned());
            paths.push((name, drive));
        }
        for mtp_path in crate::mtp::mounted_paths() {
            let name = mtp_display_name(&mtp_path);
            paths.push((name, mtp_path));
        }
        paths
    }

    pub fn open_dest_browser(&mut self, is_move: bool) {
        let quick_paths = self.build_quick_paths();
        #[cfg(unix)]
        let quick_paths = std::iter::once(("/".to_owned(), PathBuf::from("/")))
            .chain(quick_paths)
            .collect();
        let start_dir = if !self.last_operation_dest.is_empty() {
            let p = PathBuf::from(&self.last_operation_dest);
            if p.is_dir() { p } else { self.browser.current_dir.clone() }
        } else {
            self.browser.current_dir.clone()
        };
        let mut db = DestBrowserState::new(start_dir.clone(), quick_paths, is_move, true);
        db.navigate_to(start_dir);
        self.dest_browser = Some(db);
        self.input_mode = if is_move { InputMode::MovePath } else { InputMode::CopyPath };
    }

    fn poll_mtp_devices(&mut self) {
        if !cfg!(target_os = "linux") {
            return;
        }
        if let Some(result) = self.mtp_scan.as_ref().map(|rx| rx.try_recv()) {
            match result {
                Ok(phones) => {
                    self.mtp_phones = phones;
                    self.sync_phone_refresh = true;
                    self.mtp_scan = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.mtp_scan = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if (self.screen == AppScreen::Browser || self.healer.screen == HealerScreen::SyncProfiles
                || self.sync_profiles.iter().any(|(_, profile)| profile.on_connect))
            && self.mtp_scan.is_none()
            && self.last_mtp_scan.is_none_or(|last| last.elapsed().as_secs() >= 3)
        {
            let (tx, rx) = std::sync::mpsc::channel();
            self.mtp_scan = Some(rx);
            self.last_mtp_scan = Some(std::time::Instant::now());
            thread::spawn(move || {
                let _ = tx.send(crate::mtp::discover());
            });
        }
    }

    fn jump_to_mtp(&mut self) {
        if self.pending_mtp_jump.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending_mtp_jump = Some(rx);
        thread::spawn(move || {
            let result = crate::mtp::mounted_paths().into_iter().next().map(Ok)
                .unwrap_or_else(|| {
                    crate::mtp::discover().first()
                        .ok_or_else(|| "No MTP phone found. Unlock it and enable USB File transfer.".to_owned())
                        .and_then(|phone| crate::mtp::mount_phone(&phone.uri))
                });
            let _ = tx.send(result);
        });
        self.notification = Some(("Opening MTP storage…".to_owned(), 60));
    }

    fn resize_previews(&mut self) {
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        let Ok(window) = crossterm::terminal::window_size() else {
            return;
        };
        let Some(cell_size) = crate::preview::terminal_cell_size(&window) else {
            return;
        };
        if picker.font_size == cell_size {
            return;
        }

        picker.font_size = cell_size;
        self.image_graphics.request(None);
        self.image_graphics_request = None;
        self.current_image_protocol = None;
        self.cover_graphics.request(None);
        self.cover_graphics_request = None;
        self.current_cover_protocol = None;
        self.cover_frame_pending = false;
    }

    pub fn handle_event(&mut self, event: Event) {
        match event {
            Event::Key(key) => self.handle_key(key),
            Event::Paste(content) => self.handle_paste(content),
            Event::Resize => self.resize_previews(),
            Event::Tick => {
                self.poll_mtp_devices();
                self.poll_sync();
                self.poll_auto_sync();
                self.search.poll();
                self.podcasts.poll();
                if let Some(path) = self.podcasts.play_ready.take() {
                    self.queue.add(path.clone());
                    self.queue.current_index = self.queue.items.iter().position(|p| p == &path);
                    self.audio.play(path);
                }
                let update_interval = crate::updater::check_interval(&self.update.lock().unwrap());
                if self.last_update_check.elapsed() >= update_interval {
                    crate::updater::spawn_check(self.update.clone());
                    self.last_update_check = std::time::Instant::now();
                }
                self.offer_update();
                // Detect 'm' key release: no 'm' press for 300ms means the key was let go.
                // The short-tap mark action happens immediately on key press so moving the
                // cursor during this window cannot mark a different track.
                if let Some(last) = self.m_last_press
                    && last.elapsed() >= std::time::Duration::from_millis(300) {
                        self.m_hold_start = None;
                        self.m_last_press = None;
                        self.m_hold_path = None;
                        self.m_select_all_triggered = false;
                        self.m_clear_all_triggered = false;
                    }
                self.poll_bulk_tag_progress();
                self.poll_audio_conversion();
                self.drive_scan_ticks += 1;
                if self.drive_scan_ticks >= 20 {
                    self.drive_scan_ticks = 0;
                    if self.config.auto_mount && !crate::shared_player_client() {
                        self.automount.scan();
                    }
                    let mounted = self.automount.take_mounted();
                    if !mounted.is_empty() {
                        let names: Vec<&str> = mounted
                            .iter()
                            .map(|p| p.rsplit('/').next().unwrap_or(p))
                            .collect();
                        self.notification = Some((format!("Mounted {}", names.join(", ")), 60));
                    }
                    let fresh = scan_external_drives();
                    if fresh != self.external_drives {
                        self.external_drives = fresh;
                        // Refresh browser if it's showing a media directory
                        let cur = &self.browser.current_dir;
                        if cur == Path::new("/media")
                            || cur.starts_with("/run/media")
                            || cur == Path::new("/Volumes")
                        {
                            self.browser.refresh();
                        }
                    }
                }
                if let Some((_, ref mut ticks)) = self.notification {
                    if *ticks == 0 {
                        self.notification = None;
                    } else {
                        *ticks -= 1;
                    }
                }
                if let Some(ref mut db) = self.dest_browser {
                    db.poll_pending();
                    db.poll_phones();
                }
                if let Some(result) = self.pending_mtp_jump.as_ref().and_then(|rx| rx.try_recv().ok()) {
                    self.pending_mtp_jump = None;
                    match result {
                        Ok(path) if self.screen == AppScreen::Browser && self.input_mode == InputMode::Normal => {
                            self.browser.current_dir = path;
                            self.browser.refresh();
                            self.browser.file_index = 0;
                            self.notification = None;
                        }
                        Ok(_) => self.notification = Some(("MTP storage is ready".to_owned(), 60)),
                        Err(error) => self.notification = Some((error, 100)),
                    }
                }
                // Si la operación terminó limpia sin errores, refresca el browser automáticamente
                let mut should_refresh = false;
                {
                    let mut progress = self.file_progress.lock().unwrap();
                    if let Some(state) = progress.as_mut() {
                        should_refresh = state.finished && state.error.is_none() && !state.canceled;
                        if !state.sizing && !state.finished && !state.canceled {
                            state.transfer_rate.update(
                                std::time::Instant::now(),
                                state.bytes_copied,
                                state.conflict_file.is_some(),
                            );
                        }
                    }
                }
                if should_refresh {
                    if let Some(state) = self.file_progress.lock().unwrap().take() {
                        self.notification = Some((format!("{} complete", state.op_type), 60));
                    }
                    self.browser.clear_selections();
                    self.browser.refresh();
                }
                let current_preview_path = if !self.browser.files.is_empty() && self.browser.file_index < self.browser.files.len() {
                    let path = &self.browser.files[self.browser.file_index].path;
                    if matches_image_extension(path) || matches_text_extension(path) {
                        Some(path.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };

                // Si cambió el archivo seleccionado, limpiamos cache de preview y arrancamos carga nueva
                if current_preview_path != self.last_previewed_file {
                    self.current_image_data = None;
                    self.current_image_protocol = None;
                    self.image_graphics_request = None;
                    self.image_graphics.request(None);
                    self.current_image_lines = None;
                    self.current_text_data = None;
                    self.last_previewed_file = current_preview_path.clone();
                    self.text_scroll_offset = 0;

                    self.image_error = None;
                    self.text_error = None;
                    self.loading_text.request(current_preview_path.clone().filter(|p| matches_text_extension(p)));
                    self.loading_image.request(current_preview_path.filter(|p| matches_image_extension(p)));
                }

                if let Some((path, result)) = self.loading_image.poll() {
                    match result {
                        Ok(img) => self.current_image_data = Some((path, Arc::new(img))),
                        Err(error) => self.image_error = Some(error),
                    }
                }
                if let Some((path, result)) = self.loading_text.poll() {
                    match result {
                        Ok(lines) => self.current_text_data = Some((path, lines)),
                        Err(error) => self.text_error = Some(error),
                    }
                }

                // Reading embedded art may scan a whole audio file; keep it off the UI thread.
                let track = self.audio.shared_state.lock().unwrap().current_track.clone();
                if track != self.cover_track {
                    self.cover_track = track.clone();
                    self.current_cover_path = None;
                    self.cover_lookup.request(track);
                }
                if let Some((_, Ok(path))) = self.cover_lookup.poll() {
                    self.current_cover_path = path;
                }
                if self.current_cover_path != self.last_cover_file {
                    self.current_cover_data = None;
                    self.current_cover_protocol = None;
                    self.cover_graphics_request = None;
                    self.cover_frame_pending = false;
                    self.cover_graphics.request(None);
                    self.current_cover_lines = None;
                    self.cover_error = None;
                    self.last_cover_file = self.current_cover_path.clone();
                    self.loading_cover.request(self.current_cover_path.clone());
                }
                if let Some((path, result)) = self.loading_cover.poll() {
                    match result {
                        Ok(img) => self.current_cover_data = Some((path, Arc::new(img))),
                        Err(error) => self.cover_error = Some(error),
                    }
                }

                self.update_media_controls();

                if self.library.scan_state == ScanState::Scanning {
                    self.poll_library_scan();
                }
                if let Some(deadline) = self.library_rescan_after
                    && std::time::Instant::now() >= deadline {
                        if self.library.scan_state != ScanState::Scanning {
                            self.library_rescan_after = None;
                            self.scan_library();
                        } else {
                            self.library_rescan_after = Some(
                                std::time::Instant::now() + std::time::Duration::from_millis(500)
                            );
                        }
                    }
                if self.healer.scan_state == HealScanState::Scanning {
                    self.healer.poll_scan();
                }
                if self.healer.lookup_state == HealLookupState::Searching {
                    self.healer.poll_lookup();
                }

                if !crate::shared_player_client() {
                // Detect track changes to record play/skip stats
                let (new_track, new_elapsed, new_duration) = {
                    let state = self.audio.shared_state.lock().unwrap();
                    (state.current_track.clone(), state.elapsed_secs, state.duration_secs)
                };
                if new_track != self.stats_tracking.current_track {
                    if let Some(ref old_path) = self.stats_tracking.current_track.clone() {
                        let elapsed = self.stats_tracking.last_elapsed;
                        let duration = self.stats_tracking.last_duration;
                        if self.stats_tracking.natural_finish || (duration > 0 && elapsed * 10 >= duration * 8) {
                            self.stats.record_play(old_path, elapsed);
                            self.library.invalidate_history_playlist_counts();
                        } else if elapsed >= 5 {
                            self.stats.record_skip(old_path, elapsed);
                            self.library.invalidate_history_playlist_counts();
                        }
                        self.stats_tracking.session_listen_secs += elapsed;
                        let _ = self.stats.save();
                    }
                    if new_track.is_some() {
                        if self.stats_tracking.session_start_ts == 0 {
                            self.stats_tracking.session_start_ts = unix_ts_secs();
                        }
                        self.stats_tracking.session_tracks += 1;
                    }
                    self.stats_tracking.current_track = new_track;
                    self.stats_tracking.natural_finish = false;
                }
                self.stats_tracking.last_elapsed = new_elapsed;
                self.stats_tracking.last_duration = new_duration;
                }
            }
            Event::AudioFinished => {
                self.handle_audio_finished();
            }
            Event::MediaPlayPause => {
                self.toggle_playback();
            }
            Event::MediaPlay => {
                if self.audio.shared_state.lock().unwrap().status != PlaybackStatus::Playing {
                    self.toggle_playback();
                }
            }
            Event::MediaPause => {
                if self.audio.shared_state.lock().unwrap().status == PlaybackStatus::Playing {
                    self.audio.pause();
                }
            }
            Event::MediaNext => {
                if self.radio_tuned() {
                    self.radio_step(1);
                } else if self.is_queue_search_active() {
                    if let Some(next_path) = self.next_search_result() {
                        self.audio.play(next_path);
                        self.sync_queue_selection();
                    }
                } else {
                    let shuffle = {
                        let state = self.audio.shared_state.lock().unwrap();
                        state.shuffle
                    };
                    if let Some(next_path) = self.queue.next(shuffle) {
                        self.audio.play(next_path);
                        self.sync_queue_selection();
                    }
                }
            }
            Event::MediaPrev => {
                if self.radio_tuned() {
                    self.radio_step(-1);
                } else if self.is_queue_search_active() {
                    if let Some(prev_path) = self.prev_search_result() {
                        self.audio.play(prev_path);
                        self.sync_queue_selection();
                    }
                } else {
                    let shuffle = {
                        let state = self.audio.shared_state.lock().unwrap();
                        state.shuffle
                    };
                    if let Some(prev_path) = self.queue.prev(shuffle) {
                        self.audio.play(prev_path);
                        self.sync_queue_selection();
                    }
                }
            }
            Event::MediaSeek(direction, duration) => {
                let seconds = duration.as_secs() as i64;
                let sign = match direction {
                    souvlaki::SeekDirection::Forward => 1,
                    souvlaki::SeekDirection::Backward => -1,
                };
                self.seek_relative(seconds * sign);
            }
            Event::MediaSetPosition(duration) => {
                self.audio.seek(duration);
            }
            Event::LibraryChanged => {
                // Debounce: wait 2s after the last change before triggering a rescan
                self.library_rescan_after = Some(
                    std::time::Instant::now() + std::time::Duration::from_secs(2)
                );
            }
            Event::ThemeChanged => {
                self.theme = crate::theme::Theme::load();
            }
        }
    }

    fn handle_audio_finished(&mut self) {
        self.stats_tracking.natural_finish = true;

        let (repeat, shuffle) = {
            let state = self.audio.shared_state.lock().unwrap();
            (state.repeat, state.shuffle)
        };

        let search_active = self.is_queue_search_active();

        match repeat {
            RepeatMode::One => {
                if let Some(path) = self.queue.current_track() {
                    self.audio.play(path);
                }
            }
            RepeatMode::All => {
                if search_active {
                    if let Some(next_path) = self.next_search_result() {
                        self.audio.play(next_path);
                        self.sync_queue_selection();
                    } else {
                        self.queue.current_index = None;
                        if let Some(next_path) = self.next_search_result() {
                            self.audio.play(next_path);
                            self.sync_queue_selection();
                        }
                    }
                } else if let Some(next_path) = self.queue.next(shuffle) {
                    self.audio.play(next_path);
                    self.sync_queue_selection();
                } else {
                    // Llegamos al final de la cola — damos vuelta al inicio
                    if !self.queue.items.is_empty() {
                        self.queue.current_index = None;
                        if let Some(next_path) = self.queue.next(shuffle) {
                            self.audio.play(next_path);
                            self.sync_queue_selection();
                        }
                    }
                }
            }
            RepeatMode::Off => {
                if search_active {
                    if let Some(next_path) = self.next_search_result() {
                        self.audio.play(next_path);
                        self.sync_queue_selection();
                    }
                } else if let Some(next_path) = self.queue.next(shuffle) {
                    self.audio.play(next_path);
                    self.sync_queue_selection();
                }
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if !self.audio_conversion.running() {
                self.quit();
            }
            return;
        }

        if self.input_mode == InputMode::Normal && self.sync_hidden && key.code == KeyCode::F(8) {
            self.sync_hidden = false;
            self.input_mode = InputMode::Sync;
            return;
        }

        if self.screen == AppScreen::Podcasts && self.input_mode == InputMode::Normal && self.podcasts.prompt.is_some() {
            self.podcasts.edit_key(key);
            return;
        }

        if !self.show_help && matches!(self.input_mode, InputMode::Normal | InputMode::FullscreenVisualizer)
            && key.code == KeyCode::Char('q') {
                self.quit();
                return;
            }

        // Mientras hay una operación de archivo activa, solo procesamos teclas de conflicto/cancelar
        if self.is_file_operation_active() {
            let mut dismiss = false;
            let mut notify_conflict = false;
            #[cfg(target_os = "linux")]
            let mut cancel_upload = None;
            {
                let mut p = self.file_progress.lock().unwrap();
                if let Some(ref mut state) = *p {
                    if state.conflict_file.is_some() {
                        let action = match key.code {
                            KeyCode::Char('r') => Some(ConflictAction::Replace),
                            KeyCode::Char('R') => Some(ConflictAction::ReplaceAll),
                            KeyCode::Char('s') | KeyCode::Esc => Some(ConflictAction::Skip),
                            KeyCode::Char('S') => Some(ConflictAction::SkipAll),
                            _ => None,
                        };
                        if let Some(action) = action {
                            state.conflict_action = Some(action);
                            notify_conflict = true;
                        }
                    } else if state.finished || state.error.is_some() {
                        if key.code == KeyCode::Esc || key.code == KeyCode::Enter {
                            dismiss = true;
                        }
                    } else if key.code == KeyCode::Esc && !state.canceled {
                        state.canceled = true;
                        state.current_file = "Canceling...".to_string();
                        #[cfg(target_os = "linux")]
                        { cancel_upload = Some(state.native_cancel.clone()); }
                    }
                }
            }
            #[cfg(target_os = "linux")]
            if let Some(cancellable) = cancel_upload {
                use gio::prelude::CancellableExt;
                cancellable.cancel();
            }
            if notify_conflict {
                self.conflict_condvar.notify_one();
            }
            if dismiss {
                *self.file_progress.lock().unwrap() = None;
                if self.screen == AppScreen::Queue { self.queue_selected_paths.clear(); }
                else { self.browser.clear_selections(); }
                self.browser.refresh();
            }
            return;
        }

        if self.show_help {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.help_scroll = self.help_scroll.saturating_add(1);
                }
                KeyCode::PageUp => {
                    self.help_scroll = self.help_scroll.saturating_sub(10);
                }
                KeyCode::PageDown => {
                    self.help_scroll = self.help_scroll.saturating_add(10);
                }
                _ => {
                    self.show_help = false;
                    self.help_scroll = 0;
                }
            }
            return;
        }

        match self.input_mode {
            InputMode::Normal => self.handle_normal_key(key),
            InputMode::Equalizer => self.handle_equalizer_key(key),
            InputMode::SaveEqualizerPreset => self.handle_save_equalizer_preset_key(key),
            InputMode::Search => self.handle_search_key(key),
            InputMode::CreateCollection => self.handle_create_collection_key(key),
            InputMode::AddToCollectionList => self.handle_add_to_collection_list_key(key),
            InputMode::CopyPath => self.handle_dest_browser_key(key),
            InputMode::Sync => self.handle_sync_key(key),
            InputMode::SyncProfileName | InputMode::SyncProfileDelete => self.handle_sync_profile_input(key),
            InputMode::MovePath | InputMode::AddMusicFolder | InputMode::SyncProfileSource => self.handle_dest_browser_key(key),
            InputMode::ConfirmDelete => self.handle_confirm_delete_key(key),
            InputMode::RemoveLibraryTrack => self.handle_library_removal_key(key),
            InputMode::Rename => self.handle_rename_key(key),
            InputMode::CreateFolder => self.handle_create_folder_key(key),
            InputMode::TagEdit => self.handle_tag_edit_key(key),
            InputMode::BulkTagEdit => self.handle_bulk_tag_edit_key(key),
            InputMode::ConfirmDeletePlaylist => self.handle_confirm_delete_playlist_key(key),
            InputMode::ManageMusicFolders => self.handle_manage_folders_key(key),
            InputMode::ConfirmUpdate => self.handle_confirm_update_key(key),
            InputMode::ConvertAudio => self.handle_audio_conversion_key(key),
            InputMode::FullscreenVisualizer => {
                if Self::fullscreen_visualizer_key(key) || key.code == KeyCode::Esc {
                    self.input_mode = InputMode::Normal;
                } else {
                    self.handle_shared_playback_key(key);
                }
            }
        }
    }

    fn fullscreen_visualizer_key(key: KeyEvent) -> bool {
        (matches!(key.code, KeyCode::Char('V')) && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT))
            || (key.code == KeyCode::Char('v') && key.modifiers == KeyModifiers::SHIFT)
    }

    fn handle_normal_key(&mut self, key: KeyEvent) {
        // U applies a pending manual update or checks again after a failure.
        let plain_or_shift = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
        if matches!(key.code, KeyCode::Char('u') | KeyCode::Char('U')) && plain_or_shift {
            let state = self.update.lock().unwrap().clone();
            if let crate::updater::UpdateProgress::Available { .. } = state {
                self.input_mode = InputMode::ConfirmUpdate;
                return;
            }
            crate::updater::spawn_check(self.update.clone());
            self.last_update_check = std::time::Instant::now();
            return;
        }

        if key.modifiers.is_empty() && let KeyCode::Char(code) = key.code
            && let Some(&(_, _, screen)) = AppScreen::TABS.iter().find(|(number, _, _)| *number == code) {
            self.screen = screen;
            self.search.active = false;
            self.search.query.clear();
            match screen {
                AppScreen::Queue => { self.queue_selected_index = 0; self.sync_queue_selection(); }
                AppScreen::Radio => self.sync_radio_selection(),
                AppScreen::Podcasts => self.podcasts.open(),
                AppScreen::Library if self.library.scan_state == ScanState::Idle => self.scan_library(),
                _ => {}
            }
            return;
        }

        if key.code == KeyCode::Char('S') && plain_or_shift {
            let source = match self.screen {
                AppScreen::Browser => Some(crate::sync::Source::Folder(
                    self.browser.files.get(self.browser.file_index)
                        .filter(|item| item.is_dir && self.browser.focused_pane == PaneType::Files)
                        .map_or_else(|| self.browser.current_dir.clone(), |item| item.path.clone()),
                )),
                AppScreen::Library => Some(crate::sync::Source::Library),
                _ => None,
            };
            if let Some(source) = source {
                if self.sync_dialog.is_some() { return; }
                self.open_dest_browser(false);
                self.sync_source = Some(source);
                return;
            }
        }

        if key.code == KeyCode::Char('?') && plain_or_shift {
            self.show_help = true;
            self.help_scroll = 0;
            return;
        }

        if self.screen == AppScreen::Queue && Self::fullscreen_visualizer_key(key) {
            self.input_mode = InputMode::FullscreenVisualizer;
            return;
        }

        if self.screen == AppScreen::Queue && key.code == KeyCode::Char('e') && key.modifiers.is_empty() {
            self.equalizer = crate::equalizer::Settings::load();
            self.equalizer_preset = self.equalizer.presets().position(|(_, gains)| gains == self.equalizer.gains).unwrap_or(0);
            self.equalizer_message = None;
            self.input_mode = InputMode::Equalizer;
            return;
        }
        if self.screen == AppScreen::Queue && self.handle_queue_selection_key(key) { return; }
        if self.shows_player() && self.handle_shared_playback_key(key) { return; }

        if self.screen == AppScreen::Library {
            self.handle_library_normal_key(key);
            return;
        }

        if self.screen == AppScreen::Healer {
            self.handle_healer_key(key);
            return;
        }

        if self.screen == AppScreen::Podcasts && self.podcasts.key(key) { return; }

        if self.screen == AppScreen::Radio && self.handle_radio_key(key) {
            return;
        }

        // Cuando el foco está en el panel de preview de texto, las teclas de scroll se quedan aquí
        if self.screen == AppScreen::Browser && self.browser.focused_pane == PaneType::Preview {
            let is_txt = if !self.browser.files.is_empty() && self.browser.file_index < self.browser.files.len() {
                matches_text_extension(&self.browser.files[self.browser.file_index].path)
            } else {
                false
            };

            if is_txt {
                let file_path = self.browser.files[self.browser.file_index].path.clone();
                let needs_load = match &self.current_text_data {
                    Some((path, _)) => *path != file_path,
                    None => true,
                };
                if needs_load
                    && let Ok(content) = std::fs::read_to_string(&file_path) {
                        let parsed_lines: Vec<String> = content.lines().map(|s| s.to_string()).collect();
                        self.current_text_data = Some((file_path, parsed_lines));
                    }

                match key.code {
                    KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('h') => {
                        self.browser.focused_pane = PaneType::Files;
                        return;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.text_scroll_offset = self.text_scroll_offset.saturating_sub(1);
                        return;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if let Some((_, ref lines)) = self.current_text_data
                            && self.text_scroll_offset + 1 < lines.len() {
                                self.text_scroll_offset += 1;
                            }
                        return;
                    }
                    KeyCode::PageUp => {
                        self.text_scroll_offset = self.text_scroll_offset.saturating_sub(10);
                        return;
                    }
                    KeyCode::PageDown => {
                        if let Some((_, ref lines)) = self.current_text_data {
                            self.text_scroll_offset = (self.text_scroll_offset + 10).min(lines.len().saturating_sub(1));
                        }
                        return;
                    }
                    _ => {}
                }
            } else {
                match key.code {
                    KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('h') => {
                        self.browser.focused_pane = PaneType::Files;
                        return;
                    }
                    _ => {}
                }
            }
        }

        match key.code {
            KeyCode::Tab => {
                if self.screen == AppScreen::Browser {
                    let has_prev = self.has_preview();
                    self.browser.focused_pane = match self.browser.focused_pane {
                        PaneType::Directories => PaneType::Files,
                        PaneType::Files => {
                            if has_prev {
                                PaneType::Preview
                            } else {
                                PaneType::Directories
                            }
                        }
                        PaneType::Preview => PaneType::Directories,
                    };
                }
            }
            KeyCode::BackTab => {
                if self.screen == AppScreen::Browser {
                    let has_prev = self.has_preview();
                    self.browser.focused_pane = match self.browser.focused_pane {
                        PaneType::Directories => {
                            if has_prev {
                                PaneType::Preview
                            } else {
                                PaneType::Files
                            }
                        }
                        PaneType::Files => PaneType::Directories,
                        PaneType::Preview => PaneType::Files,
                    };
                }
            }
            KeyCode::Char('Q') => {
                if self.screen == AppScreen::Queue {
                    self.screen = AppScreen::Browser;
                    self.search.active = false;
                    self.search.query.clear();
                } else {
                    self.screen = AppScreen::Queue;
                    self.search.active = false;
                    self.search.query.clear();
                    self.queue_selected_index = 0;
                    self.sync_queue_selection();
                }
            }
            KeyCode::Char('C') => {
                if self.screen == AppScreen::Queue {
                    self.queue.clear();
                    self.audio.stop();
                    self.queue_selected_index = 0;
                }
            }
            KeyCode::Esc => {
                self.screen = AppScreen::Browser;
                self.search.active = false;
                self.search.query.clear();
            }
            KeyCode::Up => {
                if key.modifiers.contains(KeyModifiers::CONTROL) && self.screen == AppScreen::Queue {
                    self.move_highlighted_queue_item(true);
                } else if key.modifiers.contains(KeyModifiers::SHIFT) && self.screen == AppScreen::Browser {
                    self.browser_shift_navigate(true);
                } else {
                    if self.screen == AppScreen::Browser {
                        self.browser.shift_start = None;
                    }
                    self.navigate_up();
                }
            }
            KeyCode::Char('k') => {
                if self.screen == AppScreen::Browser {
                    self.browser.shift_start = None;
                }
                self.navigate_up();
            }
            KeyCode::Char('K') => {
                if self.screen == AppScreen::Queue {
                    self.move_highlighted_queue_item(true);
                } else if self.screen == AppScreen::Browser {
                    self.browser_shift_navigate(true);
                }
            }
            KeyCode::Down => {
                if key.modifiers.contains(KeyModifiers::CONTROL) && self.screen == AppScreen::Queue {
                    self.move_highlighted_queue_item(false);
                } else if key.modifiers.contains(KeyModifiers::SHIFT) && self.screen == AppScreen::Browser {
                    self.browser_shift_navigate(false);
                } else {
                    if self.screen == AppScreen::Browser {
                        self.browser.shift_start = None;
                    }
                    self.navigate_down();
                }
            }
            KeyCode::Char('j') => {
                if self.screen == AppScreen::Browser {
                    self.browser.shift_start = None;
                }
                self.navigate_down();
            }
            KeyCode::Char('J') => {
                if self.screen == AppScreen::Queue {
                    self.move_highlighted_queue_item(false);
                } else if self.screen == AppScreen::Browser {
                    self.browser_shift_navigate(false);
                }
            }
            KeyCode::PageUp => {
                if self.screen == AppScreen::Queue && key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.lyrics_scroll_offset = self.lyrics_scroll_offset.saturating_sub(10);
                } else {
                    if self.screen == AppScreen::Browser {
                        self.browser.shift_start = None;
                    }
                    self.navigate_page_up();
                }
            }
            KeyCode::PageDown => {
                if self.screen == AppScreen::Queue && key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.lyrics_scroll_offset += 10;
                } else {
                    if self.screen == AppScreen::Browser {
                        self.browser.shift_start = None;
                    }
                    self.navigate_page_down();
                }
            }
            KeyCode::Home => {
                if self.screen == AppScreen::Browser {
                    self.browser.shift_start = None;
                }
                self.navigate_home();
            }
            KeyCode::End => {
                if self.screen == AppScreen::Browser {
                    self.browser.shift_start = None;
                }
                self.navigate_end();
            }
            KeyCode::Left => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.seek_relative(-5);
                } else {
                    if self.screen == AppScreen::Browser {
                        self.browser.shift_start = None;
                    }
                    self.navigate_left();
                }
            }
            KeyCode::Char('h') => {
                if self.screen == AppScreen::Browser {
                    self.browser.show_hidden = !self.browser.show_hidden;
                    self.browser.refresh();
                }
            }
            KeyCode::Char('H') => self.seek_relative(-5),
            KeyCode::Right => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.seek_relative(5);
                } else {
                    if self.screen == AppScreen::Browser {
                        self.browser.shift_start = None;
                    }
                    self.navigate_right();
                }
            }
            KeyCode::Char('l') => {
                if self.screen == AppScreen::Browser {
                    self.browser.shift_start = None;
                }
                self.navigate_right();
            }
            KeyCode::Char('L') => self.seek_relative(5),
            KeyCode::Enter => {
                if self.screen == AppScreen::Browser {
                    self.browser.shift_start = None;
                }
                self.activate_item();
            }
            KeyCode::Backspace => {
                if self.screen == AppScreen::Browser {
                    self.browser.shift_start = None;
                }
                self.navigate_back();
            }
            KeyCode::Char(' ') if self.screen == AppScreen::Browser
                && key.modifiers == KeyModifiers::SHIFT =>
            {
                self.browser.select_folder_files();
            }
            KeyCode::Char(' ') => {
                if self.screen == AppScreen::Browser && (self.browser.focused_pane == PaneType::Files || self.browser.focused_pane == PaneType::Directories) {
                    // Espacio con shift_start activo hace selección de rango
                    if let Some(start) = self.browser.shift_start {
                        self.browser.toggle_range_selection(start, self.browser.file_index);
                        self.browser.shift_start = None;
                    } else {
                        let is_dir = !self.browser.files.is_empty()
                            && self.browser.file_index < self.browser.files.len()
                            && self.browser.files[self.browser.file_index].is_dir;
                        if is_dir {
                            self.browser.toggle_folder_select(self.browser.file_index);
                        } else {
                            self.browser.toggle_select_highlighted();
                        }
                    }
                } else {
                    self.toggle_playback();
                }
            }
            KeyCode::Char('*') => {
                if self.screen == AppScreen::Browser {
                    let all_selected = !self.browser.files.is_empty()
                        && self.browser.files.iter().all(|f| f.is_selected);
                    if all_selected {
                        self.browser.clear_selections();
                    } else {
                        let paths: Vec<PathBuf> = self.browser.files.iter()
                            .map(|f| f.path.clone())
                            .collect();
                        for path in paths {
                            self.browser.selected_paths.insert(path);
                        }
                        for file in &mut self.browser.files {
                            file.is_selected = true;
                        }
                    }
                }
            }
            KeyCode::Char('p') | KeyCode::Char('P') => {
                self.toggle_playback();
            }
            KeyCode::Char('n') => {
                if self.screen == AppScreen::Browser {
                    self.input_mode = InputMode::CreateFolder;
                    self.input_clear();
                } else if self.is_queue_search_active() {
                    if let Some(next_path) = self.next_search_result() {
                        self.audio.play(next_path);
                        self.sync_queue_selection();
                    }
                } else {
                    let shuffle = {
                        let state = self.audio.shared_state.lock().unwrap();
                        state.shuffle
                    };
                    if let Some(next_path) = self.queue.next(shuffle) {
                        self.audio.play(next_path);
                        self.sync_queue_selection();
                    }
                }
            }
            KeyCode::Char('b') => {
                if self.is_queue_search_active() {
                    if let Some(prev_path) = self.prev_search_result() {
                        self.audio.play(prev_path);
                        self.sync_queue_selection();
                    }
                } else {
                    let shuffle = {
                        let state = self.audio.shared_state.lock().unwrap();
                        state.shuffle
                    };
                    if let Some(prev_path) = self.queue.prev(shuffle) {
                        self.audio.play(prev_path);
                        self.sync_queue_selection();
                    }
                }
            }
            KeyCode::Char('s') => {
                self.audio.stop();
                self.queue.current_index = None;
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                let current_vol = {
                    let state = self.audio.shared_state.lock().unwrap();
                    state.volume
                };
                let new_vol = current_vol.saturating_add(5).min(100);
                self.audio.set_volume(new_vol);
                self.config.default_volume = new_vol;
                let _ = self.config.save();
            }
            KeyCode::Char('-') => {
                let current_vol = {
                    let state = self.audio.shared_state.lock().unwrap();
                    state.volume
                };
                let new_vol = current_vol.saturating_sub(5);
                self.audio.set_volume(new_vol);
                self.config.default_volume = new_vol;
                let _ = self.config.save();
            }
            KeyCode::Char('r') => {
                let new_repeat = {
                    let mut state = self.audio.shared_state.lock().unwrap();
                    state.repeat = match state.repeat {
                        RepeatMode::Off => RepeatMode::All,
                        RepeatMode::All => RepeatMode::One,
                        RepeatMode::One => RepeatMode::Off,
                    };
                    state.repeat
                };
                self.config.repeat = new_repeat;
                let _ = self.config.save();
            }
            KeyCode::Char('z') => {
                let next_shuffle = {
                    let mut state = self.audio.shared_state.lock().unwrap();
                    state.shuffle = !state.shuffle;
                    state.shuffle
                };
                if next_shuffle {
                    self.queue.shuffle_items();
                }
                self.sync_queue_selection();
                self.config.shuffle = next_shuffle;
                let _ = self.config.save();
            }
            KeyCode::Char('q') => {
                if !self.browser.selected_paths.is_empty() {
                    let mut audio_paths: Vec<PathBuf> = Vec::new();
                    for p in self.browser.selected_paths.iter() {
                        if p.is_dir() {
                            for entry in walkdir::WalkDir::new(p)
                                .into_iter()
                                .filter_entry(|e| !e.file_name().to_string_lossy().starts_with('.'))
                                .flatten()
                            {
                                if entry.file_type().is_file() && matches_audio_extension(entry.path()) {
                                    audio_paths.push(entry.path().to_path_buf());
                                }
                            }
                        } else if matches_audio_extension(p) {
                            audio_paths.push(p.clone());
                        }
                    }
                    crate::sorting::sort_paths(&mut audio_paths);
                    self.queue.add_many(audio_paths);
                    self.browser.clear_selections();
                } else if self.screen == AppScreen::Browser {
                    match self.browser.focused_pane {
                        PaneType::Directories => {}
                        PaneType::Files => {
                            if !self.browser.files.is_empty() {
                                let item = &self.browser.files[self.browser.file_index];
                                if item.is_dir {
                                    // Si es carpeta, metemos todos los audios que encuentre adentro
                                    let mut paths = Vec::new();
                                    for entry in walkdir::WalkDir::new(&item.path)
                                        .into_iter()
                                        .filter_entry(|e| {
                                            let name = e.file_name().to_string_lossy();
                                            !name.starts_with('.')
                                        })
                                        .flatten()
                                    {
                                        let p = entry.path();
                                        if p.is_file() && matches_audio_extension(p) {
                                            paths.push(p.to_path_buf());
                                        }
                                    }
                                    if !paths.is_empty() {
                                        crate::sorting::sort_paths(&mut paths);
                                        self.queue.add_many(paths);
                                        self.sync_queue_selection();
                                    }
                                } else {
                                    let path = item.path.clone();
                                    if matches_audio_extension(&path) {
                                        self.queue.add(path);
                                    }
                                }
                            }
                        }
                        PaneType::Preview => {}
                    }
                }
            }

            KeyCode::Char('a') => {
                if self.screen == AppScreen::Browser {
                    if !self.browser.selected_paths.is_empty() {
                        // Expand any selected folders to audio file paths
                        let mut audio_paths: Vec<PathBuf> = Vec::new();
                        for p in self.browser.selected_paths.iter() {
                            if p.is_dir() {
                                for entry in walkdir::WalkDir::new(p)
                                    .into_iter()
                                    .filter_entry(|e| !e.file_name().to_string_lossy().starts_with('.'))
                                    .flatten()
                                {
                                    if entry.file_type().is_file() && matches_audio_extension(entry.path()) {
                                        audio_paths.push(entry.path().to_path_buf());
                                    }
                                }
                            } else if matches_audio_extension(p) {
                                audio_paths.push(p.clone());
                            }
                        }
                        crate::sorting::sort_paths(&mut audio_paths);
                        self.library_pending_add_paths = audio_paths;
                        self.selected_add_collection_index = 0;
                        self.input_mode = InputMode::AddToCollectionList;
                    } else if !self.browser.files.is_empty() && self.browser.file_index < self.browser.files.len() {
                        let (is_dir, item_path) = {
                            let item = &self.browser.files[self.browser.file_index];
                            (item.is_dir, item.path.clone())
                        };
                        if is_dir {
                            let in_library = self.config.music_folders.iter().any(|f| {
                                item_path.starts_with(resolve_path(f))
                            });
                            if !in_library {
                                self.notification = Some(("Folder not in Library — press 'm' to add it first".to_string(), 80));
                            } else {
                                let mut paths: Vec<PathBuf> = Vec::new();
                                for entry in walkdir::WalkDir::new(&item_path)
                                    .into_iter()
                                    .filter_entry(|e| !e.file_name().to_string_lossy().starts_with('.'))
                                    .flatten()
                                {
                                    let p = entry.path().to_path_buf();
                                    if p.is_file() && matches_audio_extension(&p) {
                                        paths.push(p);
                                    }
                                }
                                if !paths.is_empty() {
                                    crate::sorting::sort_paths(&mut paths);
                                    self.library_pending_add_paths = paths;
                                    self.selected_add_collection_index = 0;
                                    self.input_mode = InputMode::AddToCollectionList;
                                }
                            }
                        } else if matches_audio_extension(&item_path) {
                            self.library_pending_add_paths = vec![item_path];
                            self.selected_add_collection_index = 0;
                            self.input_mode = InputMode::AddToCollectionList;
                        }
                    }
                }
            }

            KeyCode::Char('/') => {
                self.input_mode = InputMode::Search;
                self.search.active = true;
                self.search.query.clear();
                let root = if !self.browser.files.is_empty() && self.browser.file_index < self.browser.files.len() {
                    let item = &self.browser.files[self.browser.file_index];
                    if item.is_dir {
                        item.path.clone()
                    } else {
                        item.path.parent()
                            .map(|p| p.to_path_buf())
                            .unwrap_or_else(|| self.browser.current_dir.clone())
                    }
                } else {
                    self.browser.current_dir.clone()
                };
                self.search.search_root = Some(root);
            }
            KeyCode::Char('v') => {
                if self.shows_player() {
                    self.config.visualizer_mode = match self.config.visualizer_mode {
                        VisualizerMode::Spectrum => VisualizerMode::Mirror,
                        VisualizerMode::Mirror => VisualizerMode::Waveform,
                        VisualizerMode::Waveform => VisualizerMode::SignalLevels,
                        VisualizerMode::SignalLevels => VisualizerMode::Spectrum,
                    };
                    let _ = self.config.save();
                } else {
                    if !self.browser.selected_paths.is_empty() {
                        self.open_dest_browser(false);
                    }
                }
            }
            KeyCode::Char('y') => {
                if !self.browser.selected_paths.is_empty() {
                    self.open_dest_browser(true);
                }
            }
            KeyCode::Char('Y') => {
                if self.screen == AppScreen::Browser {
                    let paths = self.get_active_paths();
                    if !paths.is_empty() {
                        let _ = Self::copy_paths_to_clipboard(&paths);
                    }
                }
            }
            KeyCode::Char('d') => {
                if self.screen == AppScreen::Queue {
                    self.delete_highlighted_queue_item();
                } else {
                    if !self.browser.selected_paths.is_empty() {
                        self.input_mode = InputMode::ConfirmDelete;
                    }
                }
            }
            KeyCode::Char('x') if self.screen == AppScreen::Browser && key.modifiers.is_empty() => {
                self.open_audio_conversion();
            }
            KeyCode::Char('x') => {
                if self.screen == AppScreen::Queue {
                    self.delete_highlighted_queue_item();
                }
            }
            KeyCode::Char('<') | KeyCode::Char(',') => {
                if self.shows_player() {
                    let mut current_decay = self.config.visualizer_decay;
                    current_decay = (current_decay - 0.02).max(0.50);
                    self.config.visualizer_decay = current_decay;
                    if let Ok(mut state) = self.audio.shared_state.lock() {
                        state.visualizer_decay = current_decay;
                    }
                    let _ = self.config.save();
                }
            }
            KeyCode::Char('>') | KeyCode::Char('.') => {
                if self.shows_player() {
                    let mut current_decay = self.config.visualizer_decay;
                    current_decay = (current_decay + 0.02).min(0.99);
                    self.config.visualizer_decay = current_decay;
                    if let Ok(mut state) = self.audio.shared_state.lock() {
                        state.visualizer_decay = current_decay;
                    }
                    let _ = self.config.save();
                }
            }
            KeyCode::F(2) => {
                if self.screen == AppScreen::Browser {
                    match self.browser.focused_pane {
                        PaneType::Directories => {}
                        PaneType::Files => {
                            if !self.browser.files.is_empty() && self.browser.file_index < self.browser.files.len() {
                                let target_path = self.browser.files[self.browser.file_index].path.clone();
                                let name = target_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                self.input_set(name);
                                self.rename_target = Some(target_path);
                                self.input_mode = InputMode::Rename;
                            }
                        }
                        PaneType::Preview => {}
                    }
                }
            }
            KeyCode::Char('m') => {
                if self.screen == AppScreen::Browser
                    && let Some(item) = self.browser.files.get(self.browser.file_index)
                        && item.is_dir {
                            let path = item.path.clone();
                            self.add_library_folder(&path);
                        }
            }
            KeyCode::Char('M') => {
                if self.screen == AppScreen::Browser {
                    self.jump_to_mtp();
                }
            }
            KeyCode::Char('E')
                if self.screen == AppScreen::Browser => {
                    self.jump_to_external_drives();
                }
            _ => {}
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter | KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
                if self.search.query.trim().is_empty() {
                    self.search.active = false;
                }
            }
            KeyCode::Backspace => {
                self.search.query.pop();
                if self.screen == AppScreen::Browser {
                    let root = self.search.search_root.clone().unwrap_or_else(|| self.browser.current_dir.clone());
                    self.search.execute(&[root]);
                } else if self.screen == AppScreen::Queue {
                    self.queue_selected_index = 0;
                } else if self.screen == AppScreen::Library {
                    self.library.track_index = 0;
                } else if self.screen == AppScreen::Radio {
                    self.radio_selected_index = 0;
                }
            }
            KeyCode::Char(c) => {
                self.search.query.push(c);
                if self.screen == AppScreen::Browser {
                    let root = self.search.search_root.clone().unwrap_or_else(|| self.browser.current_dir.clone());
                    self.search.execute(&[root]);
                } else if self.screen == AppScreen::Queue {
                    self.queue_selected_index = 0;
                } else if self.screen == AppScreen::Library {
                    self.library.track_index = 0;
                } else if self.screen == AppScreen::Radio {
                    self.radio_selected_index = 0;
                }
            }
            _ => {}
        }
    }

    fn handle_create_folder_key(&mut self, key: KeyEvent) {
        if let Some(picker) = &mut self.dest_browser {
            match key.code {
                KeyCode::Enter => {
                    let name = std::ffi::OsStr::new(self.input_value.trim());
                    if Path::new(name).file_name() != Some(name) {
                        picker.folder_error = Some("Enter a single folder name.".to_owned());
                        return;
                    }
                    let path = picker.current_dir.join(name);
                    match std::fs::create_dir(&path) {
                        Ok(()) => {
                            if self.browser.current_dir == picker.current_dir {
                                self.browser.refresh();
                            }
                            picker.navigate_to(path);
                            picker.dir_index = 0;
                        }
                        Err(error) => {
                            picker.folder_error = Some(format!("Could not create folder: {error}"));
                            return;
                        }
                    }
                }
                KeyCode::Esc => {}
                _ => {
                    picker.folder_error = None;
                    self.edit_folder_name(key);
                    return;
                }
            }
            picker.folder_error = None;
            self.input_mode = if picker.is_move { InputMode::MovePath } else { InputMode::CopyPath };
            self.input_clear();
            return;
        }

        match key.code {
            KeyCode::Enter => {
                let folder_name = self.input_value.trim().to_string();
                if !folder_name.is_empty() {
                    let new_dir_path = self.browser.current_dir.join(folder_name);
                    let _ = std::fs::create_dir_all(new_dir_path);
                    self.browser.refresh();
                }
                self.input_mode = InputMode::Normal;
                self.input_clear();
            }
            KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
                self.input_clear();
            }
            _ => self.edit_folder_name(key),
        }
    }

    fn edit_folder_name(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Backspace => self.input_delete_before_cursor(),
            KeyCode::Delete => self.input_delete_after_cursor(),
            KeyCode::Left => self.input_move_left(),
            KeyCode::Right => self.input_move_right(),
            KeyCode::Home => self.input_cursor = 0,
            KeyCode::End => self.input_cursor = self.input_value.chars().count(),
            KeyCode::Char(c) => self.input_insert_char(c),
            _ => {}
        }
    }

    fn handle_create_collection_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => {
                if !self.input_value.trim().is_empty() {
                    self.collections.create_collection(&self.input_value);
                }
                self.input_mode = InputMode::Normal;
                self.input_clear();
            }
            KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
                self.input_clear();
            }
            KeyCode::Backspace => {
                self.input_delete_before_cursor();
            }
            KeyCode::Delete => {
                self.input_delete_after_cursor();
            }
            KeyCode::Left => {
                self.input_move_left();
            }
            KeyCode::Right => {
                self.input_move_right();
            }
            KeyCode::Home => {
                self.input_cursor = 0;
            }
            KeyCode::End => {
                self.input_cursor = self.input_value.chars().count();
            }
            KeyCode::Char(c) => {
                self.input_insert_char(c);
            }
            _ => {}
        }
    }

    // Inserta un carácter respetando la posición del cursor (trabaja en char-indices, no bytes)
    fn input_insert_char(&mut self, c: char) {
        let byte_pos = self.input_value.char_indices()
            .nth(self.input_cursor)
            .map(|(i, _)| i)
            .unwrap_or(self.input_value.len());
        self.input_value.insert(byte_pos, c);
        self.input_cursor += 1;
    }

    fn input_delete_before_cursor(&mut self) {
        if self.input_cursor > 0 {
            let byte_pos = self.input_value.char_indices()
                .nth(self.input_cursor - 1)
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.input_value.remove(byte_pos);
            self.input_cursor -= 1;
        }
    }

    fn input_delete_after_cursor(&mut self) {
        if self.input_cursor < self.input_value.chars().count() {
            let byte_pos = self.input_value.char_indices()
                .nth(self.input_cursor)
                .map(|(i, _)| i)
                .unwrap_or(self.input_value.len());
            self.input_value.remove(byte_pos);
        }
    }

    fn input_move_left(&mut self) {
        if self.input_cursor > 0 {
            self.input_cursor -= 1;
        }
    }

    fn input_move_right(&mut self) {
        if self.input_cursor < self.input_value.chars().count() {
            self.input_cursor += 1;
        }
    }

    fn input_clear(&mut self) {
        self.input_value.clear();
        self.input_cursor = 0;
    }

    fn input_set(&mut self, value: String) {
        self.input_cursor = value.chars().count();
        self.input_value = value;
    }

    fn handle_equalizer_key(&mut self, key: KeyEvent) {
        use crate::equalizer::{BANDS, MAX_GAIN};
        let presets = self.equalizer.preset_count();
        match key.code {
            KeyCode::Esc | KeyCode::Char('e') => self.input_mode = InputMode::Normal,
            KeyCode::Up => self.equalizer_band = self.equalizer_band.saturating_sub(1),
            KeyCode::Down => self.equalizer_band = (self.equalizer_band + 1).min(BANDS.len() - 1),
            KeyCode::Tab => self.equalizer_preset = (self.equalizer_preset + 1) % presets,
            KeyCode::BackTab => self.equalizer_preset = (self.equalizer_preset + presets - 1) % presets,
            KeyCode::Left | KeyCode::Right => {
                let change = if key.code == KeyCode::Right { 1 } else { -1 };
                let gain = &mut self.equalizer.gains[self.equalizer_band];
                let updated = (*gain + change).clamp(-MAX_GAIN, MAX_GAIN);
                if updated != *gain {
                    *gain = updated;
                    self.apply_equalizer();
                }
            }
            KeyCode::Enter => {
                let gains = self.equalizer.presets().nth(self.equalizer_preset).map(|(_, gains)| gains);
                if let Some(gains) = gains {
                    self.equalizer.gains = gains;
                    self.equalizer.enabled = true;
                    self.apply_equalizer();
                }
            }
            KeyCode::Char('b') => {
                self.equalizer.enabled = !self.equalizer.enabled;
                self.apply_equalizer();
            }
            KeyCode::Char('s') => {
                self.input_clear();
                self.equalizer_message = None;
                self.input_mode = InputMode::SaveEqualizerPreset;
            }
            _ => {}
        }
    }

    fn apply_equalizer(&mut self) {
        self.audio.set_equalizer(self.equalizer.output_gains());
        self.equalizer_message = self.equalizer.save().err().map(|error| format!("Could not save equalizer: {error}"));
    }

    fn handle_save_equalizer_preset_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.input_clear();
                self.equalizer_message = None;
                self.input_mode = InputMode::Equalizer;
            }
            KeyCode::Enter => {
                let mut settings = self.equalizer.clone();
                let result = settings.save_preset(&self.input_value).map_err(str::to_owned)
                    .and_then(|index| settings.save().map(|()| index).map_err(|error| error.to_string()));
                match result {
                    Ok(index) => {
                        self.equalizer = settings;
                        self.equalizer_preset = index;
                        self.equalizer_message = Some(format!("Saved preset: {}", self.input_value.trim()));
                        self.input_clear();
                        self.input_mode = InputMode::Equalizer;
                    }
                    Err(error) => self.equalizer_message = Some(error),
                }
            }
            KeyCode::Left => self.input_move_left(),
            KeyCode::Right => self.input_move_right(),
            KeyCode::Home => self.input_cursor = 0,
            KeyCode::End => self.input_cursor = self.input_value.chars().count(),
            KeyCode::Backspace => self.input_delete_before_cursor(),
            KeyCode::Delete => self.input_delete_after_cursor(),
            KeyCode::Char(character) if !character.is_control()
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
                && self.input_value.chars().count() < 40 => self.input_insert_char(character),
            _ => {}
        }
    }

    fn handle_rename_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => {
                if let Some(target) = self.rename_target.take() {
                    let new_name = self.input_value.trim().to_string();
                    if !new_name.is_empty() {
                        let mut new_path = target.clone();
                        new_path.set_file_name(&new_name);

                        if let Err(_e) = std::fs::rename(&target, &new_path) {
                        } else {
                            // Si el archivo renombrado estaba seleccionado, actualizamos la selección
                            if self.browser.selected_paths.contains(&target) {
                                self.browser.selected_paths.remove(&target);
                                self.browser.selected_paths.insert(new_path.clone());
                            }

                            self.browser.refresh();

                            if let Some(pos) = self.browser.files.iter().position(|f| f.path == new_path) {
                                self.browser.file_index = pos;
                            }
                        }
                    }
                }
                self.input_mode = InputMode::Normal;
                self.input_clear();
            }
            KeyCode::Esc => {
                self.rename_target = None;
                self.input_mode = InputMode::Normal;
                self.input_clear();
            }
            KeyCode::Backspace => {
                self.input_delete_before_cursor();
            }
            KeyCode::Delete => {
                self.input_delete_after_cursor();
            }
            KeyCode::Left => {
                self.input_move_left();
            }
            KeyCode::Right => {
                self.input_move_right();
            }
            KeyCode::Home => {
                self.input_cursor = 0;
            }
            KeyCode::End => {
                self.input_cursor = self.input_value.chars().count();
            }
            KeyCode::Char(c) => {
                self.input_insert_char(c);
            }
            _ => {}
        }
    }

    // Ensures any selected folders (or their parents) are indexed in the library.
    // Called right before clearing selections after a playlist add.
    fn ensure_selections_in_library(&mut self) {
        // Prefer the original folder selections; fall back to parent dirs of audio files.
        let mut folders: Vec<PathBuf> = self.browser.selected_paths.iter()
            .filter(|p| p.is_dir())
            .cloned()
            .collect();

        if folders.is_empty() {
            let mut seen = std::collections::HashSet::new();
            for p in &self.library_pending_add_paths {
                if let Some(parent) = p.parent() {
                    let parent = parent.to_path_buf();
                    if seen.insert(parent.clone()) {
                        folders.push(parent);
                    }
                }
            }
        }

        let mut added = false;
        for folder in folders {
            if self.config.add_music_folder(&folder) {
                added = true;
            }
        }
        if added {
            self.restart_library_watcher();
            self.scan_library();
            self.notification = Some(("Added to library — scanning now".to_string(), 60));
        }
    }

    fn handle_add_to_collection_list_key(&mut self, key: KeyEvent) {
        // While the "New playlist" inline input is active, handle text editing
        if self.add_coll_creating {
            match key.code {
                KeyCode::Enter => {
                    let name = self.input_value.trim().to_string();
                    if !name.is_empty() {
                        self.collections.create_collection(&name);
                        self.ensure_selections_in_library();
                        let paths = std::mem::take(&mut self.library_pending_add_paths);
                        if !paths.is_empty() {
                            self.collections.add_to_collection(&name, paths);
                        }
                        self.browser.clear_selections();
                    }
                    self.add_coll_creating = false;
                    self.input_clear();
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Esc => {
                    self.add_coll_creating = false;
                    self.input_clear();
                }
                KeyCode::Backspace => { self.input_delete_before_cursor(); }
                KeyCode::Delete    => { self.input_delete_after_cursor(); }
                KeyCode::Left      => { self.input_move_left(); }
                KeyCode::Right     => { self.input_move_right(); }
                KeyCode::Char(c)   => { self.input_insert_char(c); }
                _ => {}
            }
            return;
        }

        // Index 0 = virtual "New playlist" entry; 1..=N = existing collections
        let coll_names: Vec<String> = {
            let mut v: Vec<String> = self.collections.collections.keys().cloned().collect();
            v.sort();
            v
        };
        let total = coll_names.len() + 1; // +1 for "New playlist"

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if self.selected_add_collection_index > 0 {
                    self.selected_add_collection_index -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected_add_collection_index + 1 < total {
                    self.selected_add_collection_index += 1;
                }
            }
            KeyCode::Enter => {
                if self.selected_add_collection_index == 0 {
                    // Activate inline "New playlist" input
                    self.add_coll_creating = true;
                    self.input_clear();
                } else {
                    let idx = self.selected_add_collection_index - 1;
                    if idx < coll_names.len() {
                        let name = coll_names[idx].clone();
                        self.ensure_selections_in_library();
                        let paths = std::mem::take(&mut self.library_pending_add_paths);
                        if !paths.is_empty() {
                            self.collections.add_to_collection(&name, paths);
                        }
                        self.browser.clear_selections();
                    }
                    self.input_mode = InputMode::Normal;
                }
            }
            KeyCode::Esc => {
                self.library_pending_add_paths.clear();
                self.add_coll_creating = false;
                self.input_clear();
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
    }

    fn open_music_folder_picker(&mut self) {
        let home = dirs::home_dir();
        let music = dirs::audio_dir().filter(|path| path.is_dir());
        let start_dir = music.clone().or_else(|| home.clone())
            .unwrap_or_else(|| self.browser.current_dir.clone());
        let mut quick_paths = Vec::new();
        if let Some(path) = music {
            quick_paths.push(("Music".to_owned(), path));
        }
        if let Some(path) = home {
            quick_paths.push(("Home".to_owned(), path));
        }
        quick_paths.extend(self.build_quick_paths());
        let mut picker = DestBrowserState::new(start_dir.clone(), quick_paths, false, false);
        picker.focus = DestBrowserFocus::Dirs;
        picker.navigate_to(start_dir);
        self.dest_browser = Some(picker);
        self.input_mode = InputMode::AddMusicFolder;
    }

    fn add_library_folder(&mut self, path: &PathBuf) {
        let message = if !path.is_dir() {
            "Folder is unavailable"
        } else if self.config.add_music_folder(path) {
            self.restart_library_watcher();
            self.scan_library();
            "Added to Library — scanning now"
        } else {
            "Already in Library"
        };
        self.notification = Some((message.to_owned(), 50));
    }

    fn handle_dest_browser_key(&mut self, key: KeyEvent) {
        let selecting_sync_source = self.input_mode == InputMode::SyncProfileSource;
        let selecting_folder = selecting_sync_source || self.input_mode == InputMode::AddMusicFolder;
        if key.code != KeyCode::Esc && self.dest_browser.as_ref().is_some_and(|db| db.phone_mount.is_some()) {
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.dest_browser = None;
                self.sync_source = None;
                self.sync_profile_draft = None;
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Char('L') if selecting_sync_source => self.choose_sync_source(crate::sync::Source::Library),
            KeyCode::Enter if selecting_folder => {
                if let Some(picker) = &self.dest_browser
                    && picker.focus == DestBrowserFocus::Dirs
                    && !picker.loading
                {
                    let path = if picker.dir_index == 0 {
                        picker.current_dir.clone()
                    } else {
                        picker.dirs[picker.dir_index - picker.first_dir_index].clone()
                    };
                    self.dest_browser = None;
                    self.input_mode = InputMode::Normal;
                    if selecting_sync_source {
                        self.choose_sync_source(crate::sync::Source::Folder(path));
                    } else {
                        self.add_library_folder(&path);
                    }
                } else if self.dest_browser.as_ref().is_some_and(|picker| picker.focus == DestBrowserFocus::Quick) {
                    self.dest_browser_quick_key(key);
                }
            }
            KeyCode::Tab => {
                if let Some(ref mut db) = self.dest_browser {
                    db.phone_status = None;
                    db.focus = match db.focus {
                        DestBrowserFocus::Quick => DestBrowserFocus::Dirs,
                        DestBrowserFocus::Dirs => DestBrowserFocus::Quick,
                    };
                }
            }
            KeyCode::Char('c') | KeyCode::Char('C') if !selecting_folder => {
                self.confirm_transfer_destination();
            }
            _ => {
                let is_quick = self.dest_browser
                    .as_ref()
                    .map(|db| db.focus == DestBrowserFocus::Quick)
                    .unwrap_or(false);
                if is_quick {
                    self.dest_browser_quick_key(key);
                } else {
                    self.dest_browser_dirs_key(key);
                }
            }
        }
    }

    fn dest_browser_quick_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(ref mut db) = self.dest_browser
                    && db.quick_index > 0 { db.quick_index -= 1; }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(ref mut db) = self.dest_browser {
                    let n = db.quick_paths.len();
                    if db.quick_index + 1 < n { db.quick_index += 1; }
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(db) = &mut self.dest_browser
                    && let Some((_, target)) = db.quick_paths.get(db.quick_index).cloned()
                {
                    db.phone_status = None;
                    match target {
                        QuickTarget::Directory(path) => {
                            db.navigate_to(path);
                            db.focus = DestBrowserFocus::Dirs;
                        }
                        QuickTarget::Phone(uri) => {
                            let (tx, rx) = std::sync::mpsc::channel();
                            db.phone_mount = Some(rx);
                            db.phone_status = Some("Mounting phone…".to_owned());
                            thread::spawn(move || { let _ = tx.send(crate::mtp::mount_phone(&uri)); });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn dest_browser_dirs_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(ref mut db) = self.dest_browser { db.move_up(); }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(ref mut db) = self.dest_browser { db.move_down(); }
            }
            KeyCode::Enter => {
                if let Some(db) = &mut self.dest_browser
                    && !db.loading
                {
                    match db.dir_index {
                        0 => self.confirm_transfer_destination(),
                        1 => {
                            self.input_clear();
                            self.input_mode = InputMode::CreateFolder;
                        }
                        _ => db.enter_highlighted(),
                    }
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if let Some(ref mut db) = self.dest_browser
                    && !db.loading {
                        db.enter_highlighted();
                    }
            }
            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => {
                if let Some(ref mut db) = self.dest_browser { db.go_up(); }
            }
            _ => {}
        }
    }

    fn sync_description(source: &crate::sync::Source, phone: bool) -> &'static str {
        use crate::sync::Source;
        match (source, phone) {
            (Source::Library, true) => "music library to phone",
            (Source::Library, false) => "music library to folder",
            (Source::Folder(_), true) => "files to phone",
            (Source::Folder(_), false) => "files between folders",
        }
    }

    fn confirm_transfer_destination(&mut self) {
        if let Some(db) = self.dest_browser.take() {
            self.last_operation_dest = db.current_dir.to_string_lossy().into_owned();
            self.input_mode = InputMode::Normal;
            if let Some(source) = self.sync_source.take() {
                if let Some((name, previous)) = self.sync_profile_draft.take() {
                    let result = crate::sync::profile_for_picker(source, db.current_dir).and_then(|mut profile| {
                        profile.on_connect = previous.as_ref().is_some_and(|old| old.on_connect
                            && old.phone == profile.phone && old.destination == profile.destination)
                            && crate::sync::can_auto_sync(&profile);
                        crate::sync::save_profile(&name.clone().into(), &profile, previous.is_some())
                    });
                    self.profile_feedback(result, "Profile saved.");
                } else {
                    #[cfg(target_os = "linux")]
                    let phone = crate::mtp::destination_uri(&db.current_dir).is_some();
                    #[cfg(not(target_os = "linux"))]
                    let phone = false;
                    self.sync_description = Self::sync_description(&source, phone);
                    self.start_sync_preview(move |cancel| crate::sync::plan_for_picker(source, db.current_dir, cancel));
                }
            } else {
                self.start_file_operation(db.current_dir, db.is_move);
            }
        }
    }

    fn start_sync_preview(&mut self, plan: impl FnOnce(&crate::sync::Cancellation) -> anyhow::Result<crate::sync::Plan> + Send + 'static) {
        let (send, receive) = std::sync::mpsc::channel();
        self.sync_dialog = Some(SyncDialog::Planning(receive));
        self.sync_scroll = 0;
        self.sync_hidden = false;
        self.sync_cancel = Default::default();
        let cancel = self.sync_cancel.clone();
        self.input_mode = InputMode::Sync;
        thread::spawn(move || { let _ = send.send(plan(&cancel)); });
    }

    fn poll_auto_sync(&mut self) {
        if self.sync_phone_refresh {
            self.sync_phone_refresh = false;
            self.auto_synced.retain(|name| self.sync_profiles.iter().any(|(profile_name, profile)|
                name == profile_name && crate::sync::phone_connected(profile, &self.mtp_phones)));
        }
        if self.input_mode != InputMode::Normal || self.sync_dialog.is_some() || self.show_help || self.is_file_operation_active()
            || self.podcasts.prompt.is_some() || self.library.tag_editor.is_some()
            || self.library.bulk_tag_editor.is_some() {
            return;
        }
        let Some((name, profile)) = self.sync_profiles.iter().find(|(name, profile)| profile.on_connect
            && !self.auto_synced.contains(name) && crate::sync::can_auto_sync(profile)
            && crate::sync::phone_connected(profile, &self.mtp_phones))
            .cloned() else { return; };
        self.auto_synced.insert(name.clone());
        self.sync_description = Self::sync_description(&profile.source, profile.phone.is_some());
        self.start_sync_transfer(&format!("Preparing {name}…"), move |cancel| crate::sync::plan_named(&name.into(), profile, cancel));
    }

    fn start_sync_transfer(&mut self, message: &str,
        plan: impl FnOnce(&crate::sync::Cancellation) -> anyhow::Result<crate::sync::Plan> + Send + 'static) {
        let (send, receive) = std::sync::mpsc::channel();
        self.input_mode = InputMode::Sync;
        self.sync_hidden = false;
        self.sync_cancel = Default::default();
        let cancel = self.sync_cancel.clone();
        self.sync_dialog = Some(SyncDialog::Transferring(receive, message.into()));
        thread::spawn(move || {
            let result = plan(&cancel).and_then(|plan| plan.apply(&cancel, |index, total, path| {
                let _ = send.send(SyncUpdate::Progress(format!("{index}/{total}  {}", path.display())));
            }));
            let _ = send.send(SyncUpdate::Finished(result));
        });
    }

    fn refresh_sync_profiles(&mut self) {
        match crate::sync::list_profiles() {
            Ok(profiles) => {
                self.sync_profiles = profiles;
                self.sync_profile_index = self.sync_profile_index.min(self.sync_profiles.len().saturating_sub(1));
            }
            Err(error) => self.sync_profile_message = format!("{error:#}"),
        }
    }

    fn profile_feedback(&mut self, result: anyhow::Result<()>, success: &str) {
        self.sync_profile_message = match result {
            Ok(()) => success.into(),
            Err(error) => format!("{error:#}"),
        };
        self.refresh_sync_profiles();
    }

    fn handle_sync_profiles_key(&mut self, key: KeyEvent) {
        let selected = self.sync_profiles.get(self.sync_profile_index).cloned();
        match (key.code, selected) {
            (KeyCode::Esc, _) => self.healer.screen = HealerScreen::Menu,
            (KeyCode::Up | KeyCode::Char('k'), _) => self.sync_profile_index = self.sync_profile_index.saturating_sub(1),
            (KeyCode::Down | KeyCode::Char('j'), _) => {
                self.sync_profile_index = (self.sync_profile_index + 1).min(self.sync_profiles.len().saturating_sub(1));
            }
            (KeyCode::Char('n'), _) => {
                self.input_clear();
                self.sync_profile_message.clear();
                self.input_mode = InputMode::SyncProfileName;
            }
            (KeyCode::Char('e'), Some((name, profile))) => {
                let folder = match &profile.source {
                    crate::sync::Source::Folder(folder) => Some(folder.clone()),
                    crate::sync::Source::Library => None,
                };
                self.sync_profile_draft = Some((name, Some(profile)));
                self.open_sync_source_picker(folder);
            }
            (KeyCode::Enter, Some((name, profile))) if self.sync_dialog.is_none() => {
                self.sync_description = Self::sync_description(&profile.source, profile.phone.is_some());
                self.start_sync_preview(move |cancel| crate::sync::plan_named(&name.into(), profile, cancel));
            }
            (KeyCode::Char('d'), Some((name, profile))) => {
                self.sync_profile_draft = Some((name, Some(profile)));
                self.input_mode = InputMode::SyncProfileDelete;
            }
            (KeyCode::Char('a'), Some((name, mut profile))) => {
                if !crate::sync::can_auto_sync(&profile) {
                    self.sync_profile_message = "Sync on connect needs a phone with a stable MTP address.".into();
                    return;
                }
                profile.on_connect = !profile.on_connect;
                if crate::sync::phone_connected(&profile, &self.mtp_phones) {
                    self.auto_synced.insert(name.clone());
                }
                let status = if profile.on_connect { "Enabled for the next connection." } else { "Sync on connect disabled." };
                self.profile_feedback(crate::sync::save_profile(&name.into(), &profile, true), status);
            }
            _ => {}
        }
    }

    fn open_sync_source_picker(&mut self, folder: Option<PathBuf>) {
        self.open_music_folder_picker();
        if let Some(picker) = self.dest_browser.as_mut() {
            #[cfg(unix)]
            picker.quick_paths.insert(0, ("/".into(), QuickTarget::Directory(PathBuf::from("/"))));
            picker.navigate_to(folder.filter(|folder| folder.is_dir())
                .unwrap_or_else(|| self.browser.current_dir.clone()));
        }
        self.input_mode = InputMode::SyncProfileSource;
    }

    fn choose_sync_source(&mut self, source: crate::sync::Source) {
        self.open_dest_browser(false);
        self.sync_source = Some(source);
        self.sync_profile_message.clear();
    }

    fn handle_sync_profile_input(&mut self, key: KeyEvent) {
        match (self.input_mode, key.code) {
            (_, KeyCode::Esc) => {
                self.sync_profile_draft = None;
                self.input_mode = InputMode::Normal;
            }
            (InputMode::SyncProfileName, KeyCode::Enter) => {
                let name = self.input_value.trim().to_owned();
                if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                    || self.sync_profiles.iter().any(|(existing, _)| existing == &name) {
                    self.sync_profile_message = "Use a unique name with letters, numbers, hyphens or underscores.".into();
                    return;
                }
                self.sync_profile_draft = Some((name, None));
                self.sync_profile_message.clear();
                self.open_sync_source_picker(None);
            }
            (InputMode::SyncProfileDelete, KeyCode::Enter) => {
                if let Some((name, _)) = self.sync_profile_draft.take() {
                    self.profile_feedback(crate::sync::remove_profile(&name), "Profile deleted.");
                }
                self.input_mode = InputMode::Normal;
            }
            (InputMode::SyncProfileName, _) => self.edit_folder_name(key),
            _ => {}
        }
    }

    fn handle_sync_key(&mut self, key: KeyEvent) {
        match (key.code, self.sync_dialog.as_ref()) {
            (KeyCode::Char('t' | 'T'), Some(SyncDialog::Planning(_) | SyncDialog::Transferring(..)))
                if self.sync_description.ends_with("to phone") => self.sync_cancel.trust_existing(),
            (KeyCode::Char('h' | 'H'), Some(SyncDialog::Planning(_) | SyncDialog::Transferring(..))) => {
                self.sync_hidden = true;
                self.input_mode = InputMode::Normal;
            }
            (KeyCode::Esc | KeyCode::Char('c' | 'C'), Some(SyncDialog::Planning(_) | SyncDialog::Transferring(..))) => {
                self.sync_cancel.stop();
            }
            (KeyCode::Esc, _) | (KeyCode::Enter, Some(SyncDialog::Result(_))) => {
                self.sync_dialog = None;
                self.sync_hidden = false;
                self.input_mode = InputMode::Normal;
            }
            (KeyCode::Up, Some(SyncDialog::Preview(_))) => {
                self.sync_scroll = self.sync_scroll.saturating_sub(1);
            }
            (KeyCode::Down, Some(SyncDialog::Preview(plan))) => {
                self.sync_scroll = (self.sync_scroll + 1).min(plan.len().saturating_sub(1));
            }
            (KeyCode::Enter, Some(SyncDialog::Preview(_))) => {
                let Some(SyncDialog::Preview(plan)) = self.sync_dialog.take() else { return; };
                self.start_sync_transfer("Starting transfer…", move |_| Ok(plan));
            }
            _ => {}
        }
    }

    fn poll_sync(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let next = match self.sync_dialog.as_mut() {
            Some(SyncDialog::Planning(worker)) => match worker.try_recv() {
                Ok(_) if self.sync_cancel.stopped() => Some(SyncDialog::Result("Sync cancelled.".into())),
                Ok(Ok(plan)) if plan.len() == 0 => Some(SyncDialog::Result("Already up to date.".into())),
                Ok(Ok(plan)) => Some(SyncDialog::Preview(plan)),
                Ok(Err(error)) => Some(SyncDialog::Result(format!("Could not plan sync: {error:#}"))),
                Err(TryRecvError::Disconnected) => Some(SyncDialog::Result("Sync worker stopped.".into())),
                Err(TryRecvError::Empty) => None,
            },
            Some(SyncDialog::Transferring(worker, message)) => loop {
                match worker.try_recv() {
                    Ok(SyncUpdate::Progress(progress)) => *message = progress,
                    Ok(SyncUpdate::Finished(_)) if self.sync_cancel.stopped() => break Some(SyncDialog::Result("Sync cancelled.".into())),
                    Ok(SyncUpdate::Finished(result)) => break Some(SyncDialog::Result(match result {
                        Ok(()) => "Sync complete.".into(),
                        Err(error) => format!("Sync stopped: {error:#}"),
                    })),
                    Err(TryRecvError::Disconnected) => break Some(SyncDialog::Result("Sync worker stopped.".into())),
                    Err(TryRecvError::Empty) => break None,
                }
            },
            _ => None,
        };
        if let Some(next) = next {
            if self.sync_hidden && matches!(next, SyncDialog::Result(_)) {
                if let SyncDialog::Result(message) = next {
                    self.notification = Some((format!("Sync of {} — {message}", self.sync_description), 160));
                }
                self.sync_dialog = None;
                self.sync_hidden = false;
            } else {
                self.sync_dialog = Some(next);
            }
        }
    }

    fn handle_confirm_delete_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                let _ = self.browser.delete_selected();
                self.browser.refresh();
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
    }

    // Opens the update popup once per new version, when nothing else needs the keyboard.
    fn offer_update(&mut self) {
        if !self.config.auto_update
            || self.input_mode != InputMode::Normal
            || self.show_help
            || self.is_file_operation_active()
            || self.library.tag_editor.is_some()
            || self.library.bulk_tag_editor.is_some()
        {
            return;
        }
        let version = match &*self.update.lock().unwrap() {
            crate::updater::UpdateProgress::Available { release } => release.version.clone(),
            _ => return,
        };
        if self.prompted_update.as_ref() != Some(&version) {
            self.prompted_update = Some(version);
            self.input_mode = InputMode::ConfirmUpdate;
        }
    }

    fn handle_confirm_update_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                let state = self.update.lock().unwrap().clone();
                if let crate::updater::UpdateProgress::Available { release } = state {
                    // Quit cleanly; main installs the update and relaunches Stash.
                    self.pending_update = Some(release);
                    self.quit();
                }
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
    }

    fn toggle_playback(&self) {
        let (status, radio) = {
            let state = self.audio.shared_state.lock().unwrap();
            (state.status, state.radio.as_ref().map(|r| (r.station.clone(), r.connecting)))
        };
        match status {
            PlaybackStatus::Playing => self.audio.pause(),
            PlaybackStatus::Paused => self.audio.resume(),
            PlaybackStatus::Stopped => {
                if let Some((station, connecting)) = radio {
                    // Cancel a pending connection, or tune in again after a drop.
                    if connecting {
                        self.audio.pause();
                    } else {
                        self.audio.play_stream(station);
                    }
                } else if let Some(track) = self.queue.current_track() {
                    self.audio.play(track);
                } else if self.screen == AppScreen::Browser && self.browser.focused_pane == PaneType::Files && !self.browser.files.is_empty() {
                    let path = self.browser.files[self.browser.file_index].path.clone();
                    if matches_audio_extension(&path) {
                        self.audio.play(path);
                    }
                }
            }
        }
    }

    // Inicia selección de rango con Shift+flecha; guarda el punto de inicio la primera vez
    fn browser_shift_navigate(&mut self, up: bool) {
        if self.browser.shift_start.is_none() {
            self.browser.shift_start = Some(self.browser.file_index);
        }
        if up {
            self.browser.move_up();
        } else {
            self.browser.move_down();
        }
    }

    fn queue_copy_paths(&self) -> Vec<PathBuf> {
        let selected: Vec<PathBuf> = self.queue.items.iter()
            .filter(|path| self.queue_selected_paths.contains(*path)).cloned().collect();
        if !selected.is_empty() { return selected; }
        self.get_filtered_queue_indices().get(self.queue_selected_index)
            .map(|&(_, index)| vec![self.queue.items[index].clone()]).unwrap_or_default()
    }

    fn handle_queue_selection_key(&mut self, key: KeyEvent) -> bool {
        let visible = self.get_filtered_queue_indices();
        match key.code {
            KeyCode::Insert => {
                if let Some(&(_, index)) = visible.get(self.queue_selected_index) {
                    let path = self.queue.items[index].clone();
                    if !self.queue_selected_paths.remove(&path) { self.queue_selected_paths.insert(path); }
                }
            }
            KeyCode::Up | KeyCode::Down if key.modifiers == KeyModifiers::SHIFT => {
                if let Some(&(_, index)) = visible.get(self.queue_selected_index) {
                    self.queue_selected_paths.insert(self.queue.items[index].clone());
                    if key.code == KeyCode::Up { self.navigate_up(); } else { self.navigate_down(); }
                    if let Some(&(_, index)) = visible.get(self.queue_selected_index) {
                        self.queue_selected_paths.insert(self.queue.items[index].clone());
                    }
                }
            }
            KeyCode::Char('*') => {
                let all_selected = visible.iter().all(|&(_, index)| self.queue_selected_paths.contains(&self.queue.items[index]));
                for (_, index) in visible {
                    let path = self.queue.items[index].clone();
                    if all_selected { self.queue_selected_paths.remove(&path); } else { self.queue_selected_paths.insert(path); }
                }
            }
            KeyCode::Char('c') if key.modifiers.is_empty() => {
                if !self.queue_copy_paths().is_empty() { self.open_dest_browser(false); }
            }
            _ => return false,
        }
        true
    }

    fn navigate_up(&mut self) {
        match self.screen {
            AppScreen::Browser => {
                if self.search.active {
                    if !self.search.results.is_empty() && self.search.selected_index > 0 {
                        self.search.selected_index -= 1;
                    }
                } else {
                    self.browser.move_up();
                }
            }
            AppScreen::Queue => {
                if self.queue_items_len() > 0 && self.queue_selected_index > 0 {
                    self.queue_selected_index -= 1;
                }
            }
            AppScreen::Library => {}
            AppScreen::Healer | AppScreen::Radio | AppScreen::Podcasts => {}
        }
    }

    fn navigate_down(&mut self) {
        match self.screen {
            AppScreen::Browser => {
                if self.search.active {
                    if !self.search.results.is_empty() && self.search.selected_index + 1 < self.search.results.len() {
                        self.search.selected_index += 1;
                    }
                } else {
                    self.browser.move_down();
                }
            }
            AppScreen::Queue => {
                let len = self.queue_items_len();
                if len > 0 && self.queue_selected_index + 1 < len {
                    self.queue_selected_index += 1;
                }
            }
            AppScreen::Library => {}
            AppScreen::Healer | AppScreen::Radio | AppScreen::Podcasts => {}
        }
    }

    fn navigate_left(&mut self) {
        if self.screen == AppScreen::Browser {
            match self.browser.focused_pane {
                PaneType::Preview => {
                    self.browser.focused_pane = PaneType::Files;
                }
                PaneType::Files | PaneType::Directories => {
                    if !self.browser.files.is_empty() && self.browser.file_index < self.browser.files.len() {
                        let item = self.browser.files[self.browser.file_index].clone();
                        if item.is_dir && item.is_expanded {
                            self.browser.expanded_paths.remove(&item.path);
                            self.browser.refresh();
                        } else {
                            // Si el item tiene profundidad, saltamos al padre visible en la lista
                            let mut found_parent = false;
                            if item.depth > 0 {
                                for i in (0..self.browser.file_index).rev() {
                                    if self.browser.files[i].is_dir && self.browser.files[i].depth < item.depth {
                                        self.browser.file_index = i;
                                        found_parent = true;
                                        break;
                                    }
                                }
                            }
                            if !found_parent {
                                self.browser.go_to_parent();
                            }
                        }
                    } else {
                        self.browser.go_to_parent();
                    }
                }
            }
            self.browser.refresh();
        }
    }

    fn navigate_right(&mut self) {
        if self.screen == AppScreen::Browser {
            match self.browser.focused_pane {
                PaneType::Directories => {
                    self.browser.focused_pane = PaneType::Files;
                }
                PaneType::Files => {
                    if !self.browser.files.is_empty() && self.browser.file_index < self.browser.files.len() {
                        let item = self.browser.files[self.browser.file_index].clone();
                        if item.is_dir {
                            if !item.is_expanded {
                                self.browser.expanded_paths.insert(item.path.clone());
                                self.browser.refresh();
                            } else if self.browser.file_index + 1 < self.browser.files.len() {
                                self.browser.file_index += 1;
                            }
                        } else if self.has_preview() {
                            self.browser.focused_pane = PaneType::Preview;
                        }
                    }
                }
                PaneType::Preview => {}
            }
            self.browser.refresh();
        }
    }

    fn navigate_back(&mut self) {
        match self.screen {
            AppScreen::Browser => {
                if self.search.active {
                    self.search.active = false;
                    self.search.query.clear();
                } else {
                    self.browser.go_to_parent();
                }
            }
            AppScreen::Queue => {
                if self.search.active {
                    self.search.active = false;
                    self.search.query.clear();
                    self.sync_queue_selection();
                } else {
                    self.screen = AppScreen::Browser;
                }
            }
            AppScreen::Library => {}
            AppScreen::Healer | AppScreen::Radio | AppScreen::Podcasts => {}
        }
    }

    fn play_folder(&mut self, folder: &Path) {
        let mut paths: Vec<PathBuf> = walkdir::WalkDir::new(folder)
            .into_iter()
            .filter_entry(|entry| entry.depth() == 0 || !entry.file_name().to_string_lossy().starts_with('.'))
            .flatten()
            .filter(|entry| entry.file_type().is_file() && matches_audio_extension(entry.path()))
            .map(|entry| entry.into_path())
            .collect();
        crate::sorting::sort_paths(&mut paths);
        if paths.is_empty() {
            self.notification = Some(("No music found in this folder or its subfolders".into(), 60));
            return;
        }
        self.podcasts.cancel_pending_playback();
        self.queue.clear();
        self.queue.add_many(paths);
        let shuffle = self.audio.shared_state.lock().unwrap().shuffle;
        if shuffle { self.queue.shuffle_items(); }
        if let Some(path) = self.queue.next(shuffle) {
            self.audio.play(path);
            self.sync_queue_selection();
        }
    }

    fn activate_item(&mut self) {
        match self.screen {
            AppScreen::Browser => {
                if self.search.active {
                    if !self.search.results.is_empty() {
                        let path = self.search.results[self.search.selected_index].path.clone();
                        if path.is_dir() {
                            self.play_folder(&path);
                        } else if matches_audio_extension(&path) {
                            self.queue.clear();
                            self.queue.add(path.clone());
                            self.queue.current_index = Some(0);
                            self.audio.play(path);
                            self.sync_queue_selection();
                        } else {
                            Self::open_file_with_default_app(&path);
                        }
                    }
                } else {
                    if !self.browser.files.is_empty() {
                        let path = self.browser.files[self.browser.file_index].path.clone();
                        if self.browser.files[self.browser.file_index].is_dir {
                            self.play_folder(&path);
                            return;
                        }
                        if matches_audio_extension(&path) {
                            // Al dar Enter en un audio, cargamos todos los audios visibles como cola
                            self.queue.clear();

                            let mut added_idx = 0;
                            for (idx, f) in self.browser.files.iter().enumerate() {
                                if matches_audio_extension(&f.path) {
                                    self.queue.add(f.path.clone());
                                    if idx == self.browser.file_index {
                                        self.queue.current_index = Some(added_idx);
                                    }
                                    added_idx += 1;
                                }
                            }
                            // Build the shuffle order now so it is random from the start
                            self.queue.shuffle_items();

                            self.audio.play(path);
                            self.sync_queue_selection();
                        } else {
                            Self::open_file_with_default_app(&path);
                        }
                    }
                }
            }
            AppScreen::Queue => {
                let filtered = self.get_filtered_queue_indices();
                if let Some(&(_, original_idx)) = filtered.get(self.queue_selected_index)
                    && original_idx < self.queue.items.len() {
                        let path = self.queue.items[original_idx].clone();
                        self.queue.current_index = Some(original_idx);
                        self.audio.play(path);
                        self.sync_queue_selection();
                    }
            }
            AppScreen::Library => {}
            AppScreen::Healer | AppScreen::Radio | AppScreen::Podcasts => {}
        }
    }

    fn seek_relative(&self, seconds: i64) {
        let (elapsed, duration) = {
            let state = self.audio.shared_state.lock().unwrap();
            (state.elapsed_secs, state.duration_secs)
        };
        if duration > 0 {
            let new_pos = if seconds < 0 {
                elapsed.saturating_sub(seconds.unsigned_abs())
            } else {
                elapsed.saturating_add(seconds as u64).min(duration)
            };
            self.audio.seek(std::time::Duration::from_secs(new_pos));
        }
    }

    // Sincroniza queue_selected_index con el track que está sonando actualmente
    pub fn sync_queue_selection(&mut self) {
        if let Some(idx) = self.queue.current_index {
            let filtered = self.get_filtered_queue_indices();
            if let Some(pos) = filtered.iter().position(|&(_, orig_idx)| orig_idx == idx) {
                self.queue_selected_index = pos;
            }
        }
    }

    // Actualiza los metadatos y estado de reproducción en MPRIS (systray / playerctl)
    fn update_media_controls(&mut self) {
        if let Some(ref mut controls) = self.media_controls {
            let (status, current_track, metadata, elapsed, duration) = {
                let state = self.audio.shared_state.lock().unwrap();
                (state.status, state.current_track.clone(), state.metadata.clone(), state.elapsed_secs, state.duration_secs)
            };

            let status_changed = Some(status) != self.last_media_status;
            let track_changed = current_track != self.last_media_track;
            let elapsed_changed = elapsed != self.last_media_elapsed;

            let metadata_changed = metadata != self.last_media_metadata
                || self.current_cover_path != self.last_media_cover
                || duration != self.last_media_duration;
            if status_changed || track_changed || elapsed_changed || metadata_changed {
                if track_changed { self.lyrics_scroll_offset = 0; }
                if track_changed || metadata_changed {
                    let cover_url = self.current_cover_path.as_deref().and_then(Self::file_url);
                    let fallback_title = current_track.as_ref()
                        .and_then(|path| path.file_stem())
                        .map(|name| name.to_string_lossy().into_owned());

                    let result = if let Some(ref meta) = metadata {
                        let title = meta.title.as_deref().filter(|title| !title.trim().is_empty())
                            .or(fallback_title.as_deref());
                        let artist = meta.artist.as_deref();
                        let album = meta.album.as_deref();
                        let m_meta = souvlaki::MediaMetadata {
                            title,
                            artist,
                            album,
                            duration: Some(std::time::Duration::from_secs(duration)),
                            cover_url: cover_url.as_deref(),
                        };
                        controls.set_metadata(m_meta)
                    } else {
                        let m_meta = souvlaki::MediaMetadata {
                            title: fallback_title.as_deref(),
                            cover_url: cover_url.as_deref(),
                            duration: Some(std::time::Duration::from_secs(duration)),
                            ..Default::default()
                        };
                        controls.set_metadata(m_meta)
                    };
                    match result {
                        Ok(()) => {
                            self.last_media_metadata = metadata;
                            self.last_media_cover = self.current_cover_path.clone();
                            self.last_media_duration = duration;
                            self.last_media_track = current_track;
                        }
                        Err(error) => {
                            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open("debug_mpris.log") {
                                use std::io::Write;
                                let _ = writeln!(file, "set_metadata error: {error:?}");
                            }
                        }
                    }
                }

                if status_changed || elapsed_changed {
                    let progress = if duration > 0 {
                        Some(souvlaki::MediaPosition(std::time::Duration::from_secs(elapsed)))
                    } else {
                        None
                    };

                    let playback = match status {
                        PlaybackStatus::Playing => souvlaki::MediaPlayback::Playing { progress },
                        PlaybackStatus::Paused => souvlaki::MediaPlayback::Paused { progress },
                        PlaybackStatus::Stopped => souvlaki::MediaPlayback::Stopped,
                    };
                    if let Err(e) = controls.set_playback(playback)
                        && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("debug_mpris.log") {
                            use std::io::Write;
                            let _ = writeln!(f, "set_playback error: {:?}", e);
                        }

                    self.last_media_status = Some(status);
                    self.last_media_elapsed = elapsed;
                }
            }
        }
        self.update_discord_presence();
    }

    fn update_discord_presence(&mut self) {
        let (status, current_track, metadata, elapsed, duration) = {
            let state = self.audio.shared_state.lock().unwrap();
            (state.status, state.current_track.clone(), state.metadata.clone(), state.elapsed_secs, state.duration_secs)
        };

        let status_changed = Some(status) != self.last_discord_status;
        let track_changed = current_track != self.last_discord_track;

        let refresh_due = status == PlaybackStatus::Playing
            && self.last_discord_update.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(5));
        if !status_changed && !track_changed && !refresh_due {
            return;
        }

        match status {
            PlaybackStatus::Stopped | PlaybackStatus::Paused => {
                self.discord.clear_activity();
            }
            PlaybackStatus::Playing => {
                let title = metadata.as_ref()
                    .and_then(|m| m.title.clone())
                    .or_else(|| current_track.as_ref()
                        .and_then(|p| p.file_stem())
                        .map(|s| s.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| "Unknown".to_string());
                let artist = metadata.as_ref()
                    .and_then(|m| m.artist.clone())
                    .unwrap_or_default();
                self.discord.set_activity(&title, &artist, elapsed, duration);
            }
        }

        self.last_discord_update = Some(std::time::Instant::now());
        self.last_discord_status = Some(status);
        self.last_discord_track = current_track;
    }

    fn file_url(path: &Path) -> Option<String> {
        url::Url::from_file_path(std::fs::canonicalize(path).ok()?).ok().map(Into::into)
    }

    // Busca carátula: primero en disco junto al track, luego embebida con lofty y la cachea
    pub fn find_cover_art(track_path: &Path) -> Option<PathBuf> {
        if let Some(parent) = track_path.parent() {
            let common_names = ["cover.jpg", "cover.png", "folder.jpg", "folder.png", "front.jpg", "front.png", "Cover.jpg", "Cover.png", "Folder.jpg", "Folder.png"];
            for name in &common_names {
                let img_path = parent.join(name);
                if img_path.exists() && img_path.is_file() {
                    return Some(img_path);
                }
            }

            if let Ok(entries) = std::fs::read_dir(parent) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file()
                        && let Some(filename) = path.file_name().and_then(|n| n.to_str()) {
                            let lower = filename.to_lowercase();
                            if lower == "cover.jpg" || lower == "cover.png" || lower == "folder.jpg" || lower == "folder.png" || lower == "front.jpg" || lower == "front.png" {
                                return Some(path);
                            }
                        }
                }
            }
        }

        // Si no hay imagen en disco, intentamos extraerla del tag del archivo y cacheamos en disco
        if let Ok(tagged_file) = Probe::open(track_path).and_then(|p| p.options(lofty::config::ParseOptions::new().read_properties(false)).read())
            && let Some(picture) = tagged_file.tags().iter().flat_map(|tag| tag.pictures()).next() {
                    let data = picture.data();
                    if let Some(cache_dir) = dirs::cache_dir() {
                        let art_cache_dir = cache_dir.join("stash").join("album_art");
                        if std::fs::create_dir_all(&art_cache_dir).is_ok() {
                            use std::collections::hash_map::DefaultHasher;
                            use std::hash::{Hash, Hasher};

                            let mut hasher = DefaultHasher::new();
                            track_path.hash(&mut hasher);
                            let hash = hasher.finish();

                            let mime_str = picture.mime_type().map(|m| m.as_str()).unwrap_or("image/jpeg");
                            let ext = if mime_str.contains("png") { "png" } else { "jpg" };

                            let cached_path = art_cache_dir.join(format!("{}.{}", hash, ext));

                            if cached_path.exists() || std::fs::write(&cached_path, data).is_ok() {
                                return Some(cached_path);
                            }
                        }
                    }
                }

        None
    }

    // Regresa los índices de la cola filtrados por búsqueda y respetando el orden shuffle
    // Cada tupla es (índice_visual_base, índice_original_en_items)
    pub fn get_filtered_queue_indices(&self) -> Vec<(usize, usize)> {
        let is_shuffle = {
            if let Ok(state) = self.audio.shared_state.lock() {
                state.shuffle
            } else {
                false
            }
        };

        let base_indices: Vec<usize> = if is_shuffle && !self.queue.shuffle_indices.is_empty() {
            self.queue.shuffle_indices.clone()
        } else {
            (0..self.queue.items.len()).collect()
        };

        let query_lower = self.search.query.to_lowercase();
        base_indices
            .into_iter()
            .enumerate()
            .filter(|(_, orig_idx)| {
                if self.search.active && !query_lower.is_empty() {
                    if let Some(path) = self.queue.items.get(*orig_idx) {
                        let filename = path.file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
                        filename.contains(&query_lower)
                    } else {
                        false
                    }
                } else {
                    true
                }
            })
            .collect()
    }

    pub fn queue_items_len(&self) -> usize {
        self.get_filtered_queue_indices().len()
    }

    // Screens with the audio player bar and visualizer.
    pub fn shows_player(&self) -> bool {
        matches!(self.screen, AppScreen::Queue | AppScreen::Radio | AppScreen::Podcasts)
    }

    fn handle_shared_playback_key(&mut self, key: KeyEvent) -> bool {
        use crate::shortcuts::{playback_action, PlaybackAction};
        let Some(action) = playback_action(key) else {
            // Modified playback keys must not fall through to legacy/context
            // handlers and accidentally stop, seek, or start another source.
            let plain = KeyEvent::new(key.code, key.modifiers & KeyModifiers::SHIFT);
            return playback_action(plain).is_some();
        };
        match action {
            PlaybackAction::Toggle => {
                let (stopped, connecting) = { let state = self.audio.shared_state.lock().unwrap();
                    (state.status == PlaybackStatus::Stopped, state.radio.as_ref().is_some_and(|r| r.connecting)) };
                if stopped && !connecting {
                    match self.screen {
                        AppScreen::Queue => self.activate_item(),
                        AppScreen::Radio => self.tune_selected_station(),
                        AppScreen::Podcasts => self.podcasts.play_selected(),
                        _ => {}
                    }
                } else { self.toggle_playback(); }
            }
            PlaybackAction::Stop => {
                self.podcasts.cancel_pending_playback();
                self.audio.stop(); self.queue.current_index = None;
            }
            PlaybackAction::Next => self.step_playback(1),
            PlaybackAction::Previous => self.step_playback(-1),
            PlaybackAction::Volume(delta) => {
                let volume = self.audio.shared_state.lock().unwrap().volume;
                let volume = (volume as i32 + delta).clamp(0, 100) as u32;
                self.audio.set_volume(volume); self.config.default_volume = volume;
                let _ = self.config.save();
            }
            PlaybackAction::Seek(seconds) => {
                if self.radio_tuned() { self.notification = Some(("Live radio cannot seek".into(), 40)); }
                else { self.seek_relative(seconds); }
            }
            PlaybackAction::Repeat => {
                if self.screen == AppScreen::Radio { self.notification = Some(("Repeat is unavailable for live radio".into(), 40)); }
                else {
                    let repeat = { let mut state = self.audio.shared_state.lock().unwrap();
                        state.repeat = match state.repeat { RepeatMode::Off => RepeatMode::All, RepeatMode::All => RepeatMode::One, RepeatMode::One => RepeatMode::Off }; state.repeat };
                    self.config.repeat = repeat; let _ = self.config.save();
                }
            }
            PlaybackAction::Shuffle => {
                if self.screen != AppScreen::Queue { self.notification = Some(("Shuffle applies to the Player queue".into(), 40)); }
                else {
                    let shuffle = { let mut state = self.audio.shared_state.lock().unwrap(); state.shuffle = !state.shuffle; state.shuffle };
                    if shuffle { self.queue.shuffle_items(); } self.sync_queue_selection();
                    self.config.shuffle = shuffle; let _ = self.config.save();
                }
            }
            PlaybackAction::Visualizer | PlaybackAction::Decay(_) if self.screen == AppScreen::Podcasts => {
                self.notification = Some(("Visualizer controls are available in Player and Radio".into(), 40));
            }
            PlaybackAction::Visualizer => {
                self.config.visualizer_mode = match self.config.visualizer_mode {
                    VisualizerMode::Spectrum => VisualizerMode::Mirror, VisualizerMode::Mirror => VisualizerMode::Waveform,
                    VisualizerMode::Waveform => VisualizerMode::SignalLevels, VisualizerMode::SignalLevels => VisualizerMode::Spectrum };
                let _ = self.config.save();
            }
            PlaybackAction::Decay(delta) => {
                let decay = (self.config.visualizer_decay + delta).clamp(0.50, 0.99);
                self.config.visualizer_decay = decay;
                self.audio.shared_state.lock().unwrap().visualizer_decay = decay;
                let _ = self.config.save();
            }
        }
        true
    }

    fn step_playback(&mut self, delta: isize) {
        match self.screen {
            AppScreen::Radio => self.radio_step(delta),
            AppScreen::Podcasts => {
                let current = self.audio.shared_state.lock().unwrap().current_track.clone();
                self.podcasts.step_episode(delta, current.as_deref());
            }
            _ => {
                let path = if self.is_queue_search_active() {
                    if delta > 0 { self.next_search_result() } else { self.prev_search_result() }
                } else {
                    let shuffle = self.audio.shared_state.lock().unwrap().shuffle;
                    if delta > 0 { self.queue.next(shuffle) } else { self.queue.prev(shuffle) }
                };
                if let Some(path) = path { self.podcasts.cancel_pending_playback(); self.audio.play(path); self.sync_queue_selection(); }
            }
        }
    }

    fn radio_tuned(&self) -> bool {
        self.audio.shared_state.lock().unwrap().radio.is_some()
    }

    // Station indices visible with the current favorites toggle and search filter.
    pub fn radio_filtered_indices(&self) -> Vec<usize> {
        let query = if self.search.active { self.search.query.to_lowercase() } else { String::new() };
        STATIONS.iter().enumerate()
            .filter(|(_, station)| !self.radio_favorites_only || self.config.radio_favorites.iter().any(|f| f == station.slug))
            .filter(|(_, station)| query.is_empty()
                || station.name.to_lowercase().contains(&query)
                || station.genre.to_lowercase().contains(&query)
                || station.description.to_lowercase().contains(&query))
            .map(|(i, _)| i)
            .collect()
    }

    fn sync_radio_selection(&mut self) {
        let tuned = self.audio.shared_state.lock().unwrap().radio.as_ref().map(|r| r.station.slug);
        if let Some(slug) = tuned
            && let Some(pos) = self.radio_filtered_indices().iter().position(|&i| STATIONS[i].slug == slug) {
                self.radio_selected_index = pos;
            }
    }

    fn tune_selected_station(&mut self) {
        if let Some(&idx) = self.radio_filtered_indices().get(self.radio_selected_index) {
            self.audio.play_stream(STATIONS[idx].clone());
        }
    }

    // Move to the next/previous visible station and tune in, wrapping around.
    fn radio_step(&mut self, delta: isize) {
        let filtered = self.radio_filtered_indices();
        if filtered.is_empty() {
            return;
        }
        let tuned = self.audio.shared_state.lock().unwrap().radio.as_ref().map(|r| r.station.slug);
        let from = tuned
            .and_then(|slug| filtered.iter().position(|&i| STATIONS[i].slug == slug))
            .unwrap_or(self.radio_selected_index);
        let len = filtered.len() as isize;
        self.radio_selected_index = (from as isize + delta).rem_euclid(len) as usize;
        self.tune_selected_station();
    }

    fn toggle_radio_favorite(&mut self) {
        let Some(&idx) = self.radio_filtered_indices().get(self.radio_selected_index) else { return };
        let station = &STATIONS[idx];
        if let Some(pos) = self.config.radio_favorites.iter().position(|f| f == station.slug) {
            self.config.radio_favorites.remove(pos);
            self.notification = Some((format!("Removed {} from favorites", station.name), 50));
        } else {
            self.config.radio_favorites.push(station.slug.to_string());
            self.notification = Some((format!("Added {} to favorites", station.name), 50));
        }
        let _ = self.config.save();
        self.clamp_radio_selection();
    }

    fn clamp_radio_selection(&mut self) {
        let len = self.radio_filtered_indices().len();
        self.radio_selected_index = self.radio_selected_index.min(len.saturating_sub(1));
    }

    // Returns false for keys the Radio screen leaves to the global handler.
    fn handle_radio_key(&mut self, key: KeyEvent) -> bool {
        let len = self.radio_filtered_indices().len();
        let last = len.saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.radio_selected_index = self.radio_selected_index.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.radio_selected_index = (self.radio_selected_index + 1).min(last);
            }
            KeyCode::PageUp => {
                self.radio_selected_index = self.radio_selected_index.saturating_sub(10);
            }
            KeyCode::PageDown => {
                self.radio_selected_index = (self.radio_selected_index + 10).min(last);
            }
            KeyCode::Home => self.radio_selected_index = 0,
            KeyCode::End => self.radio_selected_index = last,
            KeyCode::Enter => self.tune_selected_station(),
            KeyCode::Char('l') | KeyCode::Right => self.radio_step(1),
            KeyCode::Char('h') | KeyCode::Left => self.radio_step(-1),
            KeyCode::Char('f') => self.toggle_radio_favorite(),
            KeyCode::Char('F') => {
                self.radio_favorites_only = !self.radio_favorites_only;
                self.clamp_radio_selection();
                self.sync_radio_selection();
            }
            KeyCode::Char('/') => {
                self.input_mode = InputMode::Search;
                self.search.active = true;
                self.search.query.clear();
                self.radio_selected_index = 0;
            }
            KeyCode::Esc if self.search.active || self.radio_favorites_only => {
                self.search.active = false;
                self.search.query.clear();
                self.radio_favorites_only = false;
                self.sync_radio_selection();
            }
            // Volume, help, visualizer, pause and screen keys work as everywhere else.
            KeyCode::Esc | KeyCode::Char('+' | '=' | '-' | '?' | 'v' | '<' | '>' | ',' | '.' | 'p' | 'P' | 'Q') => return false,
            _ => {}
        }
        true
    }

    fn is_queue_search_active(&self) -> bool {
        self.search.active && !self.search.query.is_empty()
    }

    fn next_search_result(&mut self) -> Option<PathBuf> {
        let filtered = self.get_filtered_queue_indices();
        if filtered.is_empty() {
            return None;
        }
        if let Some(curr) = self.queue.current_index
            && let Some(pos) = filtered.iter().position(|(_, orig)| *orig == curr) {
                let next_pos = pos + 1;
                if next_pos < filtered.len() {
                    let next_orig = filtered[next_pos].1;
                    self.queue.current_index = Some(next_orig);
                    return Some(self.queue.items[next_orig].clone());
                }
                return None;
            }
        let first_orig = filtered[0].1;
        self.queue.current_index = Some(first_orig);
        Some(self.queue.items[first_orig].clone())
    }

    fn prev_search_result(&mut self) -> Option<PathBuf> {
        let filtered = self.get_filtered_queue_indices();
        if filtered.is_empty() {
            return None;
        }
        if let Some(curr) = self.queue.current_index
            && let Some(pos) = filtered.iter().position(|(_, orig)| *orig == curr) {
                if pos > 0 {
                    let prev_orig = filtered[pos - 1].1;
                    self.queue.current_index = Some(prev_orig);
                    return Some(self.queue.items[prev_orig].clone());
                }
                return None;
            }
        let last_orig = filtered[filtered.len() - 1].1;
        self.queue.current_index = Some(last_orig);
        Some(self.queue.items[last_orig].clone())
    }

    pub fn is_file_operation_active(&self) -> bool {
        self.file_progress.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    pub fn quit(&mut self) {
        self.save_session_on_quit();
        self.podcasts.cancel_pending_playback();
        self.audio.stop();
        self.should_quit = true;
    }

    fn save_session_on_quit(&mut self) {
        if crate::shared_player_client() { return; }
        if self.stats_tracking.session_start_ts > 0 {
            let duration = self.stats_tracking.session_listen_secs;
            let tracks = self.stats_tracking.session_tracks;
            let start = self.stats_tracking.session_start_ts;
            self.stats.record_session(duration, tracks, start);
            let _ = self.stats.save();
        }
    }

    pub fn has_preview(&self) -> bool {
        if !self.browser.files.is_empty() && self.browser.file_index < self.browser.files.len() {
            let path = &self.browser.files[self.browser.file_index].path;
            matches_image_extension(path) || matches_text_extension(path)
        } else {
            false
        }
    }

    fn open_audio_conversion(&mut self) {
        let mut paths = self.get_active_paths();
        paths.retain(|path| path.is_file() && crate::search::matches_audio_extension(path));
        if paths.is_empty() {
            self.notification = Some(("Select or highlight audio files to convert".into(), 80));
            return;
        }
        paths.sort();
        self.audio_conversion = AudioConversion {
            paths,
            settings: crate::conversion::Settings::new(),
            ..AudioConversion::default()
        };
        self.input_mode = InputMode::ConvertAudio;
    }

    fn handle_audio_conversion_key(&mut self, key: KeyEvent) {
        use crate::conversion::Settings;
        let conversion = &mut self.audio_conversion;
        if conversion.running() {
            return;
        }
        if conversion.finished {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => self.input_mode = InputMode::Normal,
                KeyCode::Up => conversion.error_index = conversion.error_index.saturating_sub(1),
                KeyCode::Down if conversion.error_index + 1 < conversion.errors.len() => {
                    conversion.error_index += 1;
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc if conversion.confirm_replace => conversion.confirm_replace = false,
            KeyCode::Esc => self.input_mode = InputMode::Normal,
            KeyCode::Enter if conversion.settings.replaces_originals() && !conversion.confirm_replace => {
                conversion.confirm_replace = true;
            }
            KeyCode::Enter => {
                match crate::conversion::start(conversion.paths.clone(), conversion.settings) {
                    Ok(worker) => conversion.worker = Some(worker),
                    Err(error) => {
                        conversion.errors.push(format!("Could not start conversion: {error}"));
                        conversion.finished = true;
                    }
                }
            }
            _ if conversion.confirm_replace => {}
            KeyCode::Up | KeyCode::BackTab => {
                conversion.field = (conversion.field + Settings::ROWS - 1) % Settings::ROWS;
            }
            KeyCode::Down | KeyCode::Tab => conversion.field = (conversion.field + 1) % Settings::ROWS,
            KeyCode::Left => conversion.settings.change(conversion.field, -1),
            KeyCode::Right => conversion.settings.change(conversion.field, 1),
            _ => {}
        }
    }

    fn poll_audio_conversion(&mut self) {
        use crate::conversion::Update;
        use std::sync::mpsc::TryRecvError;
        let conversion = &mut self.audio_conversion;
        let Some(worker) = &conversion.worker else { return };
        loop {
            match worker.try_recv() {
                Ok(Update::Started(name)) => conversion.current = name,
                Ok(Update::Completed(error)) => {
                    conversion.completed += 1;
                    if let Some(error) = error {
                        conversion.errors.push(error);
                    } else {
                        conversion.succeeded += 1;
                    }
                }
                Ok(Update::Finished) => break,
                Ok(Update::Unavailable(error)) => {
                    conversion.errors.push(error);
                    break;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    conversion.errors.push("Conversion worker stopped unexpectedly".into());
                    break;
                }
            }
        }
        conversion.worker = None;
        conversion.finished = true;
        if conversion.completed > 0 {
            self.browser.clear_selections();
            self.browser.refresh();
            if self.library.scan_state != ScanState::Idle {
                self.library_rescan_after = Some(std::time::Instant::now());
            }
        }
    }

    fn get_active_paths(&self) -> Vec<PathBuf> {
        if !self.browser.selected_paths.is_empty() {
            self.browser.selected_paths.iter().cloned().collect()
        } else {
            if !self.browser.files.is_empty() && self.browser.file_index < self.browser.files.len() {
                vec![self.browser.files[self.browser.file_index].path.clone()]
            } else {
                vec![]
            }
        }
    }

    fn url_decode(s: &str) -> Result<String, std::string::FromUtf8Error> {
        let mut bytes = Vec::new();
        let mut chars = s.as_bytes().iter().peekable();
        while let Some(&b) = chars.next() {
            if b == b'%'
                && let (Some(&h), Some(&l)) = (chars.next(), chars.next())
                    && let Ok(hex_str) = std::str::from_utf8(&[h, l])
                        && let Ok(val) = u8::from_str_radix(hex_str, 16) {
                            bytes.push(val);
                            continue;
                        }
            bytes.push(b);
        }
        String::from_utf8(bytes)
    }

    // Parsea texto de drag & drop que puede venir como file:// URLs, rutas crudas, con comillas o con espacios escapados
    fn parse_dropped_paths(text: &str) -> Vec<PathBuf> {
        let mut paths = Vec::new();

        for line in text.lines() {
            let cleaned = line.trim().to_string();
            if cleaned.is_empty() {
                continue;
            }

            let mut candidate = cleaned.clone();

            if (candidate.starts_with('\'') && candidate.ends_with('\'')) ||
               (candidate.starts_with('"') && candidate.ends_with('"')) {
                candidate = candidate[1..candidate.len()-1].to_string();
            }

            if candidate.starts_with("file://")
                && let Some(stripped) = candidate.strip_prefix("file://") {
                    candidate = stripped.to_string();
                }
            if candidate.contains('%')
                && let Ok(decoded) = Self::url_decode(&candidate) {
                    candidate = decoded;
                }

            let candidate_path = PathBuf::from(&candidate);
            if candidate_path.exists() {
                paths.push(candidate_path);
                continue;
            }

            // Si el path completo no existe, puede ser que la línea tenga múltiples rutas separadas por espacios
            let mut current = String::new();
            let mut in_single_quote = false;
            let mut in_double_quote = false;
            let mut escaped = false;
            let chars = line.chars().peekable();

            for c in chars {
                if escaped {
                    current.push(c);
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '\'' && !in_double_quote {
                    in_single_quote = !in_single_quote;
                } else if c == '"' && !in_single_quote {
                    in_double_quote = !in_double_quote;
                } else if (c == ' ' || c == '\t') && !in_single_quote && !in_double_quote {
                    if !current.is_empty() {
                        let mut p_val = current.clone();
                        if p_val.starts_with("file://")
                            && let Some(stripped) = p_val.strip_prefix("file://") {
                                p_val = stripped.to_string();
                            }
                        if p_val.contains('%')
                            && let Ok(decoded) = Self::url_decode(&p_val) {
                                p_val = decoded;
                            }
                        let pb = PathBuf::from(p_val);
                        if pb.exists() {
                            paths.push(pb);
                        }
                        current.clear();
                    }
                } else {
                    current.push(c);
                }
            }
            if !current.is_empty() {
                let mut p_val = current;
                if p_val.starts_with("file://")
                    && let Some(stripped) = p_val.strip_prefix("file://") {
                        p_val = stripped.to_string();
                    }
                if p_val.contains('%')
                    && let Ok(decoded) = Self::url_decode(&p_val) {
                        p_val = decoded;
                    }
                let pb = PathBuf::from(p_val);
                if pb.exists() {
                    paths.push(pb);
                }
            }
        }

        paths
    }

    // Copia las rutas al portapapeles: primero via OSC 52 (funciona en cualquier terminal),
    // luego intenta wl-copy (Wayland) o xclip (X11) para que file managers también puedan pegar
    fn copy_paths_to_clipboard(paths: &[PathBuf]) -> Result<(), String> {
        if paths.is_empty() {
            return Err("No paths selected".to_string());
        }

        let mut plain_text = String::new();
        let mut uri_list = String::new();
        for path in paths {
            if let Ok(abs_path) = std::fs::canonicalize(path) {
                let path_str = abs_path.to_string_lossy().to_string();
                if !plain_text.is_empty() {
                    plain_text.push(' ');
                }
                plain_text.push_str(&path_str);

                uri_list.push_str("file://");
                uri_list.push_str(&path_str);
                uri_list.push('\n');
            }
        }

        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(plain_text.as_bytes());
        let osc52 = format!("\x1b]52;c;{}\x07", b64);
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(osc52.as_bytes());
        let _ = stdout.flush();

        let use_wayland = std::env::var("WAYLAND_DISPLAY").is_ok();
        if use_wayland {
            let child = std::process::Command::new("wl-copy")
                .args(["-t", "text/uri-list"])
                .stdin(std::process::Stdio::piped())
                .spawn();

            if let Ok(mut c) = child
                && c.stdin.as_mut().unwrap().write_all(uri_list.as_bytes()).is_ok() {
                    let _ = c.wait();
                }
        } else {
            let child = std::process::Command::new("xclip")
                .args(["-selection", "clipboard", "-t", "text/uri-list"])
                .stdin(std::process::Stdio::piped())
                .spawn();
            if let Ok(mut c) = child
                && c.stdin.as_mut().unwrap().write_all(uri_list.as_bytes()).is_ok() {
                    let _ = c.wait();
                }
        }

        Ok(())
    }

    fn start_drop_operation(&mut self, source_paths: Vec<PathBuf>, dest_dir: PathBuf) {
        if source_paths.is_empty() {
            return;
        }

        let total_items = source_paths.len();
        let progress = Arc::clone(&self.file_progress);
        let op_type = "Dropping".to_string();

        {
            let mut p = progress.lock().unwrap();
            *p = Some(FileOperationProgress {
                op_type: op_type.clone(),
                current_file: String::new(),
                finalizing_file: false,
                #[cfg(target_os = "linux")]
                native_cancel: gio::Cancellable::new(),
                completed_files: 0,
                total_files: total_items,
                bytes_copied: 0,
                total_bytes: 0,
                sizing: true,
                transfer_rate: TransferRate::default(),
                finished: false,
                error: None,
                canceled: false,
                conflict_file: None,
                conflict_src_size: 0,
                conflict_dest_size: 0,
                conflict_action: None,
                replace_all: false,
                skip_all: false,
            });
        }

        thread::spawn(move || {
            if !dest_dir.exists()
                && let Err(e) = std::fs::create_dir_all(&dest_dir) {
                    let mut p = progress.lock().unwrap();
                    if let Some(ref mut state) = *p {
                        state.error = Some(e.to_string());
                        state.finished = true;
                    }
                    return;
                }

            let total_bytes = Self::get_total_size(&source_paths);
            if let Some(state) = progress.lock().unwrap().as_mut() {
                state.prepare_complete(total_bytes);
            }
            let mut buffer = vec![0; 64 * 1024];
            let mut completed = 0;
            for path in source_paths {
                {
                    let p = progress.lock().unwrap();
                    if let Some(ref state) = *p
                        && state.canceled {
                            break;
                        }
                }

                if let Some(name) = path.file_name() {
                    let name_str = name.to_string_lossy().into_owned();
                    {
                        let mut p = progress.lock().unwrap();
                        if let Some(ref mut state) = *p {
                            state.current_file = name_str;
                        }
                    }

                    let dest_path = dest_dir.join(name);
                    let res = if path.is_file() {
                        Self::copy_file_with_progress(&path, &dest_path, &progress, &mut buffer)
                    } else if path.is_dir() {
                        Self::copy_dir_recursive(&path, &dest_path, &progress, &mut buffer)
                    } else {
                        Ok(())
                    };

                    if let Err(e) = res {
                        let mut p = progress.lock().unwrap();
                        if let Some(ref mut state) = *p {
                            if !state.canceled || e.kind() != std::io::ErrorKind::Interrupted {
                                state.error = Some(format!("Error on {}: {}", path.display(), e));
                            }
                            state.finished = true;
                        }
                        return;
                    }
                }

                completed += 1;
                {
                    let mut p = progress.lock().unwrap();
                    if let Some(ref mut state) = *p {
                        state.completed_files = completed;
                    }
                }
            }

            {
                let mut p = progress.lock().unwrap();
                if let Some(ref mut state) = *p {
                    state.finished = true;
                }
            }
        });
    }

    fn handle_paste(&mut self, content: String) {
        if self.screen == AppScreen::Podcasts && self.input_mode == InputMode::Normal && self.podcasts.prompt.is_some() {
            self.podcasts.paste(&content);
            return;
        }

        match self.input_mode {
            InputMode::Equalizer | InputMode::ConvertAudio | InputMode::FullscreenVisualizer => {}
            InputMode::SaveEqualizerPreset => {
                let remaining = 40_usize.saturating_sub(self.input_value.chars().count());
                for character in content.chars().filter(|character| !character.is_control()).take(remaining) {
                    self.input_insert_char(character);
                }
            }
            InputMode::CreateCollection
            | InputMode::AddToCollectionList
            | InputMode::Search
            | InputMode::Rename
            | InputMode::CreateFolder | InputMode::SyncProfileName => {
                self.input_value.push_str(&content);
            }
            InputMode::CopyPath | InputMode::Sync | InputMode::SyncProfileDelete
            | InputMode::MovePath | InputMode::AddMusicFolder | InputMode::SyncProfileSource | InputMode::RemoveLibraryTrack => {
            }
            InputMode::Normal
            | InputMode::ConfirmDelete
            | InputMode::TagEdit
            | InputMode::BulkTagEdit
            | InputMode::ConfirmDeletePlaylist
            | InputMode::ManageMusicFolders
            | InputMode::ConfirmUpdate => {
                let paths = Self::parse_dropped_paths(&content);
                if !paths.is_empty() {
                    let dest_dir = self.browser.current_dir.clone();
                    self.start_drop_operation(paths, dest_dir);
                }
            }
        }
    }

    // Lanza la operación de copia/mover en un hilo separado con soporte de resolución de conflictos
    // El hilo worker se bloquea en el Condvar cuando hay un conflicto hasta que el UI thread responda
    fn start_file_operation(&mut self, dest_dir: PathBuf, is_move: bool) {
        let paths: Vec<PathBuf> = if self.screen == AppScreen::Queue && !is_move {
            self.queue_copy_paths()
        } else {
            self.browser.selected_paths.iter().cloned().collect()
        };
        if paths.is_empty() {
            return;
        }

        let total_items = paths.len();
        let progress = Arc::clone(&self.file_progress);
        let op_type = if is_move { "Moving".to_string() } else { "Copying".to_string() };

        {
            let mut p = progress.lock().unwrap();
            *p = Some(FileOperationProgress {
                op_type: op_type.clone(),
                current_file: String::new(),
                finalizing_file: false,
                #[cfg(target_os = "linux")]
                native_cancel: gio::Cancellable::new(),
                completed_files: 0,
                total_files: total_items,
                bytes_copied: 0,
                total_bytes: 0,
                sizing: true,
                transfer_rate: TransferRate::default(),
                finished: false,
                error: None,
                canceled: false,
                conflict_file: None,
                conflict_src_size: 0,
                conflict_dest_size: 0,
                conflict_action: None,
                replace_all: false,
                skip_all: false,
            });
        }

        let condvar = Arc::clone(&self.conflict_condvar);

        thread::spawn(move || {
            if !dest_dir.exists()
                && let Err(e) = std::fs::create_dir_all(&dest_dir) {
                    let mut p = progress.lock().unwrap();
                    if let Some(ref mut state) = *p {
                        state.error = Some(e.to_string());
                        state.finished = true;
                    }
                    return;
                }

            // A selected directory already covers every selected child.
            let selected_dirs: std::collections::HashSet<_> =
                paths.iter().filter(|path| path.is_dir()).cloned().collect();
            let plan: Vec<_> = paths.into_iter()
                .filter(|path| !path.ancestors().skip(1).any(|parent| selected_dirs.contains(parent)))
                .map(|path| {
                    let size = Self::get_path_size(&path);
                    (path, size)
                })
                .collect();
            if let Some(state) = progress.lock().unwrap().as_mut() {
                state.total_files = plan.len();
                state.prepare_complete(plan.iter().map(|(_, size)| size).sum());
            }

            let mut buffer = vec![0; 64 * 1024];
            let mut completed = 0;
            for (path, prepared_size) in plan {
                {
                    let p = progress.lock().unwrap();
                    if let Some(ref state) = *p
                        && state.canceled {
                            break;
                        }
                }

                if let Some(name) = path.file_name() {
                    let name_str = name.to_string_lossy().into_owned();
                    {
                        let mut p = progress.lock().unwrap();
                        if let Some(ref mut state) = *p {
                            state.current_file = name_str.clone();
                        }
                    }

                    let dest_path = dest_dir.join(name);

                    let metadata = path.metadata().ok();
                    let native_copy = if !is_move && metadata.as_ref().is_some_and(|meta| meta.is_file()) {
                        Self::try_copy_to_mtp(&path, &dest_path, &progress, false)
                    } else {
                        None
                    };
                    let has_conflict = match &native_copy {
                        Some(result) => result.as_ref().is_err_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists),
                        None => dest_path.exists(),
                    };

                    // Ask before replacing a destination that already exists.
                    let mut skip_file = false;
                    if has_conflict {
                        let (already_skip_all, already_replace_all) = {
                            let p = progress.lock().unwrap();
                            p.as_ref().map(|s| (s.skip_all, s.replace_all)).unwrap_or((false, false))
                        };
                        if already_skip_all {
                            skip_file = true;
                        } else if !already_replace_all {
                            let src_size = metadata.as_ref().map_or(0, |meta| meta.len());
                            let dest_size = dest_path.metadata().map(|m| m.len()).unwrap_or(0);
                            {
                                let mut p = progress.lock().unwrap();
                                if let Some(ref mut state) = *p {
                                    state.conflict_file = Some(name_str.clone());
                                    state.conflict_src_size = src_size;
                                    state.conflict_dest_size = dest_size;
                                    state.conflict_action = None;
                                }
                            }
                            // Aquí nos quedamos dormidos esperando que el UI ponga la acción
                            let action = {
                                let guard = progress.lock().unwrap();
                                let mut guard = condvar
                                    .wait_while(guard, |p| {
                                        p.as_ref()
                                            .map(|s| s.conflict_action.is_none() && s.conflict_file.is_some())
                                            .unwrap_or(false)
                                    })
                                    .unwrap();
                                let action = guard.as_ref().and_then(|s| s.conflict_action.clone());
                                if let Some(ref mut state) = *guard {
                                    state.conflict_file = None;
                                    state.conflict_action = None;
                                    match &action {
                                        Some(ConflictAction::SkipAll) => state.skip_all = true,
                                        Some(ConflictAction::ReplaceAll) => state.replace_all = true,
                                        _ => {}
                                    }
                                }
                                action
                            };
                            match action {
                                Some(ConflictAction::Skip) | Some(ConflictAction::SkipAll) => {
                                    skip_file = true;
                                }
                                _ => {}
                            }
                        }
                    }

                    if skip_file {
                        completed += 1;
                        let mut p = progress.lock().unwrap();
                        if let Some(ref mut state) = *p {
                            state.completed_files = completed;
                            state.total_bytes = state.total_bytes.saturating_sub(prepared_size);
                        }
                        continue;
                    }
                    let res = if let Some(result) = native_copy.filter(|_| !has_conflict) {
                        result
                    } else if metadata.as_ref().is_some_and(|metadata| metadata.is_file()) {
                        if is_move {
                            // Intentamos rename primero (atómico en mismo FS), si falla copiamos y borramos
                            std::fs::rename(&path, &dest_path).map(|_| {
                                let mut p = progress.lock().unwrap();
                                if let Some(ref mut state) = *p {
                                    state.bytes_copied += prepared_size;
                                }
                            }).or_else(|_| {
                                Self::copy_file_with_progress(&path, &dest_path, &progress, &mut buffer).and_then(|_| {
                                    std::fs::remove_file(&path)
                                })
                            })
                        } else {
                            Self::copy_file_with_progress(&path, &dest_path, &progress, &mut buffer)
                        }
                    } else if metadata.is_some_and(|metadata| metadata.is_dir()) {
                        if is_move {
                            std::fs::rename(&path, &dest_path).map(|_| {
                                let mut p = progress.lock().unwrap();
                                if let Some(ref mut state) = *p {
                                    state.bytes_copied += prepared_size;
                                }
                            }).or_else(|_| {
                                Self::copy_dir_recursive(&path, &dest_path, &progress, &mut buffer).and_then(|_| {
                                    std::fs::remove_dir_all(&path)
                                })
                            })
                        } else {
                            Self::copy_dir_recursive(&path, &dest_path, &progress, &mut buffer)
                        }
                    } else {
                        Ok(())
                    };

                    if let Err(e) = res {
                        let mut p = progress.lock().unwrap();
                        if let Some(ref mut state) = *p {
                            if !state.canceled || e.kind() != std::io::ErrorKind::Interrupted {
                                state.error = Some(format!("Error on {}: {}", path.display(), e));
                            }
                            state.finished = true;
                        }
                        return;
                    }

                    completed += 1;
                    {
                        let mut p = progress.lock().unwrap();
                        if let Some(ref mut state) = *p {
                            state.completed_files = completed;
                        }
                    }
                }
            }

            {
                let mut p = progress.lock().unwrap();
                if let Some(ref mut state) = *p {
                    state.finished = true;
                }
            }
        });
    }

    fn copy_dir_recursive(
        src: &Path,
        dst: &Path,
        progress: &Arc<Mutex<Option<FileOperationProgress>>>,
        buffer: &mut [u8],
    ) -> std::io::Result<()> {
        {
            if let Some(ref state) = *progress.lock().unwrap()
                && state.canceled {
                    return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Operation canceled by user"));
                }
        }

        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let entry_path = entry.path();
            let dest_path = dst.join(entry.file_name());

            {
                if let Some(ref state) = *progress.lock().unwrap()
                    && state.canceled {
                        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Operation canceled by user"));
                    }
            }

            let file_type = entry.file_type()?;
            if file_type.is_dir() || (file_type.is_symlink() && entry_path.is_dir()) {
                Self::copy_dir_recursive(&entry_path, &dest_path, progress, buffer)?;
            } else {
                Self::copy_file_with_progress(&entry_path, &dest_path, progress, buffer)?;
            }
        }
        Ok(())
    }

    // Copia en bloques de 64KB actualizando el progreso por chunk para que la barra no se trabe
    fn copy_file_with_progress(
        src: &Path,
        dest: &Path,
        progress: &Arc<Mutex<Option<FileOperationProgress>>>,
        buffer: &mut [u8],
    ) -> std::io::Result<()> {
        use std::fs::File;
        use std::io::{Read, Write};

        if let Some(state) = progress.lock().unwrap().as_mut() {
            state.current_file = src.file_name().unwrap_or(src.as_os_str()).to_string_lossy().into_owned();
        }
        if let Some(result) = Self::try_copy_to_mtp(src, dest, progress, true) {
            return result;
        }

        let mut src_file = File::open(src)?;
        let mut dest_file = File::create(dest)?;

        loop {
            {
                let p = progress.lock().unwrap();
                if let Some(ref state) = *p
                    && state.canceled {
                        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Operation canceled by user"));
                    }
            }

            let bytes_read = src_file.read(buffer)?;
            if bytes_read == 0 {
                break;
            }
            dest_file.write_all(&buffer[..bytes_read])?;

            {
                let mut p = progress.lock().unwrap();
                if let Some(ref mut state) = *p {
                    state.bytes_copied += bytes_read as u64;
                }
            }
        }
        if let Some(state) = progress.lock().unwrap().as_mut() {
            state.finalizing_file = true;
        }
        // Closing the destination can block while GVfs finishes sending it.
        drop(dest_file);
        if let Some(state) = progress.lock().unwrap().as_mut() {
            state.finalizing_file = false;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn try_copy_to_mtp(
        src: &Path,
        dest: &Path,
        progress: &Arc<Mutex<Option<FileOperationProgress>>>,
        overwrite: bool,
    ) -> Option<std::io::Result<()>> {
        use gio::prelude::FileExt;

        if src.starts_with(crate::mtp::mount_dir()) {
            return None;
        }
        let uri = crate::mtp::destination_uri(dest)?;
        let mut flags = gio::FileCopyFlags::TARGET_DEFAULT_PERMS;
        flags.set(gio::FileCopyFlags::OVERWRITE, overwrite);
        let cancellable = progress.lock().unwrap().as_ref().map(|state| state.native_cancel.clone());
        let mut reported = 0;
        let mut on_progress = |current: i64, total: i64| {
            if let Some(state) = progress.lock().unwrap().as_mut() {
                if current > reported {
                    state.bytes_copied += (current - reported) as u64;
                    reported = current;
                }
                state.finalizing_file = total > 0 && current >= total;
            }
        };

        let result = gio::File::for_path(src).copy(
            &gio::File::for_uri(&uri),
            flags,
            cancellable.as_ref(),
            Some(&mut on_progress),
        );

        if let Some(state) = progress.lock().unwrap().as_mut() {
            state.finalizing_file = false;
        }
        Some(result.map_err(|error| {
            let kind = if error.matches(gio::IOErrorEnum::Cancelled) {
                std::io::ErrorKind::Interrupted
            } else if error.matches(gio::IOErrorEnum::Exists) {
                std::io::ErrorKind::AlreadyExists
            } else {
                std::io::ErrorKind::Other
            };
            std::io::Error::new(kind, error)
        }))
    }

    #[cfg(not(target_os = "linux"))]
    fn try_copy_to_mtp(
        _src: &Path,
        _dest: &Path,
        _progress: &Arc<Mutex<Option<FileOperationProgress>>>,
        _overwrite: bool,
    ) -> Option<std::io::Result<()>> {
        None
    }

    fn get_total_size(paths: &[PathBuf]) -> u64 {
        paths.iter().map(|path| Self::get_path_size(path)).sum()
    }

    fn get_path_size(path: &Path) -> u64 {
        match path.metadata() {
            Ok(metadata) if metadata.is_file() => metadata.len(),
            Ok(metadata) if metadata.is_dir() => Self::get_dir_size(path),
            _ => 0,
        }
    }

    fn get_dir_size(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| Self::get_path_size(&entry.path()))
            .sum()
    }

    fn navigate_page_up(&mut self) {
        match self.screen {
            AppScreen::Browser => {
                self.browser.page_up();
            }
            AppScreen::Queue => {
                if self.queue_items_len() > 0 {
                    self.queue_selected_index = self.queue_selected_index.saturating_sub(10);
                }
            }
            AppScreen::Library => {}
            AppScreen::Healer | AppScreen::Radio | AppScreen::Podcasts => {}
        }
    }

    fn navigate_page_down(&mut self) {
        match self.screen {
            AppScreen::Browser => {
                self.browser.page_down();
            }
            AppScreen::Queue => {
                let len = self.queue_items_len();
                if len > 0 {
                    self.queue_selected_index = (self.queue_selected_index + 10).min(len.saturating_sub(1));
                }
            }
            AppScreen::Library => {}
            AppScreen::Healer | AppScreen::Radio | AppScreen::Podcasts => {}
        }
    }

    fn navigate_home(&mut self) {
        match self.screen {
            AppScreen::Browser => {
                if !self.browser.files.is_empty() {
                    self.browser.file_index = 0;
                }
            }
            AppScreen::Queue => {
                let filtered = self.get_filtered_queue_indices();
                if !filtered.is_empty() {
                    self.queue_selected_index = 0;
                }
            }
            AppScreen::Library => {}
            AppScreen::Healer | AppScreen::Radio | AppScreen::Podcasts => {}
        }
    }

    fn navigate_end(&mut self) {
        match self.screen {
            AppScreen::Browser => {
                if !self.browser.files.is_empty() {
                    self.browser.file_index = self.browser.files.len() - 1;
                }
            }
            AppScreen::Queue => {
                let filtered = self.get_filtered_queue_indices();
                if !filtered.is_empty() {
                    self.queue_selected_index = filtered.len() - 1;
                }
            }
            AppScreen::Library => {}
            AppScreen::Healer | AppScreen::Radio | AppScreen::Podcasts => {}
        }
    }

    pub fn remove_queue_item(&mut self, index: usize) {
        if index < self.queue.items.len() {
            self.queue.items.remove(index);

            // Ajustamos current_index si apuntaba al item borrado o a uno posterior
            if let Some(curr) = self.queue.current_index {
                if curr == index {
                    self.audio.stop();
                    self.queue.current_index = None;
                } else if curr > index {
                    self.queue.current_index = Some(curr - 1);
                }
            }

            self.queue.shuffle_items();
            self.sync_queue_selection();
        }
    }

    pub fn delete_highlighted_queue_item(&mut self) {
        let filtered = self.get_filtered_queue_indices();
        if let Some(&(_, original_idx)) = filtered.get(self.queue_selected_index) {
            self.remove_queue_item(original_idx);

            let new_len = self.get_filtered_queue_indices().len();
            if new_len == 0 {
                self.queue_selected_index = 0;
            } else if self.queue_selected_index >= new_len {
                self.queue_selected_index = new_len - 1;
            }
        }
    }

    pub fn move_highlighted_queue_item(&mut self, up: bool) {
        let filtered = self.get_filtered_queue_indices();
        if let Some(&(_, original_idx)) = filtered.get(self.queue_selected_index) {
            if up {
                if original_idx > 0 {
                    self.queue.items.swap(original_idx, original_idx - 1);
                    // Ojo: hay que actualizar current_index si el swap afectó el track en reproducción
                    if self.queue.current_index == Some(original_idx) {
                        self.queue.current_index = Some(original_idx - 1);
                    } else if self.queue.current_index == Some(original_idx - 1) {
                        self.queue.current_index = Some(original_idx);
                    }
                    self.queue_selected_index = self.queue_selected_index.saturating_sub(1);
                    self.queue.shuffle_items();
                }
            } else {
                if original_idx + 1 < self.queue.items.len() {
                    self.queue.items.swap(original_idx, original_idx + 1);
                    if self.queue.current_index == Some(original_idx) {
                        self.queue.current_index = Some(original_idx + 1);
                    } else if self.queue.current_index == Some(original_idx + 1) {
                        self.queue.current_index = Some(original_idx);
                    }
                    let max_len = self.get_filtered_queue_indices().len();
                    self.queue_selected_index = (self.queue_selected_index + 1).min(max_len.saturating_sub(1));
                    self.queue.shuffle_items();
                }
            }
        }
    }

    fn handle_library_normal_key(&mut self, key: KeyEvent) {
        // Bulk tag editor intercept
        if self.library.bulk_tag_editor.is_some() {
            if self.bulk_tag_progress.is_some() {
                if matches!(key.code, KeyCode::Esc) {
                    self.notification = Some(("Bulk tag save is still running".to_string(), 40));
                }
                return;
            }
            match key.code {
                KeyCode::Esc => {
                    self.library.bulk_tag_editor = None;
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                    if let Some(ref mut ed) = self.library.bulk_tag_editor {
                        ed.active_field = (ed.active_field + 1) % 5;
                        ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                    }
                }
                KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                    if let Some(ref mut ed) = self.library.bulk_tag_editor {
                        ed.active_field = if ed.active_field == 0 { 4 } else { ed.active_field - 1 };
                        ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                    }
                }
                KeyCode::Enter => {
                    self.input_mode = InputMode::BulkTagEdit;
                }
                KeyCode::Char('w') => {
                    self.do_write_bulk_tags();
                }
                KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.do_write_bulk_tags();
                }
                _ => {}
            }
            return;
        }

        // Single tag editor takes priority when open — intercept navigation and editing keys
        if self.library.tag_editor.is_some() {
            match key.code {
                KeyCode::Esc => {
                    self.library.tag_editor = None;
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                    if let Some(ref mut ed) = self.library.tag_editor {
                        ed.active_field = (ed.active_field + 1) % 6;
                        ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                    }
                }
                KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                    if let Some(ref mut ed) = self.library.tag_editor {
                        ed.active_field = if ed.active_field == 0 { 5 } else { ed.active_field - 1 };
                        ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                    }
                }
                KeyCode::Enter => {
                    self.input_mode = InputMode::TagEdit;
                }
                KeyCode::Char('w') => {
                    self.do_write_tags();
                }
                KeyCode::Char('n') => {
                    self.navigate_tag_editor(1);
                }
                KeyCode::Char('p') => {
                    self.navigate_tag_editor(-1);
                }
                _ => {}
            }
            return;
        }

        let filter_query = if self.search.active { self.search.query.clone() } else { String::new() };

        match key.code {
            KeyCode::Char('1') => {
                self.screen = AppScreen::Browser;
                self.search.active = false;
                self.search.query.clear();
            }
            KeyCode::Char('2') => {
                self.screen = AppScreen::Queue;
                self.search.active = false;
                self.search.query.clear();
                self.queue_selected_index = 0;
                self.sync_queue_selection();
            }
            KeyCode::Char('5') => {}
            KeyCode::Tab | KeyCode::BackTab => {
                self.library.focused_panel = match self.library.focused_panel {
                    LibraryPanel::Playlists => LibraryPanel::Tracks,
                    LibraryPanel::Tracks => LibraryPanel::Playlists,
                };
            }
            KeyCode::Up | KeyCode::Char('k') => {
                match self.library.focused_panel {
                    LibraryPanel::Playlists => {
                        if self.library.playlist_index > 0 {
                            self.library.playlist_index -= 1;
                            self.library.track_index = 0;
                        }
                    }
                    LibraryPanel::Tracks => {
                        if self.library.track_index > 0 {
                            self.library.track_index -= 1;
                        }
                    }
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                match self.library.focused_panel {
                    LibraryPanel::Playlists => {
                        let count = LibraryState::playlist_names(&self.collections).len();
                        if self.library.playlist_index + 1 < count {
                            self.library.playlist_index += 1;
                            self.library.track_index = 0;
                        }
                    }
                    LibraryPanel::Tracks => {
                        let count = self.library.visible_tracks(&self.collections, &filter_query, &self.stats).len();
                        if self.library.track_index + 1 < count {
                            self.library.track_index += 1;
                        }
                    }
                }
            }
            KeyCode::Home => {
                match self.library.focused_panel {
                    LibraryPanel::Playlists => self.library.playlist_index = 0,
                    LibraryPanel::Tracks => self.library.track_index = 0,
                }
            }
            KeyCode::End => {
                match self.library.focused_panel {
                    LibraryPanel::Playlists => {
                        let count = LibraryState::playlist_names(&self.collections).len();
                        if count > 0 { self.library.playlist_index = count - 1; }
                    }
                    LibraryPanel::Tracks => {
                        let count = self.library.visible_tracks(&self.collections, &filter_query, &self.stats).len();
                        if count > 0 { self.library.track_index = count - 1; }
                    }
                }
            }
            KeyCode::PageUp => {
                match self.library.focused_panel {
                    LibraryPanel::Playlists => {
                        self.library.playlist_index = self.library.playlist_index.saturating_sub(10);
                    }
                    LibraryPanel::Tracks => {
                        self.library.track_index = self.library.track_index.saturating_sub(10);
                    }
                }
            }
            KeyCode::PageDown => {
                match self.library.focused_panel {
                    LibraryPanel::Playlists => {
                        let count = LibraryState::playlist_names(&self.collections).len();
                        self.library.playlist_index = (self.library.playlist_index + 10).min(count.saturating_sub(1));
                    }
                    LibraryPanel::Tracks => {
                        let count = self.library.visible_tracks(&self.collections, &filter_query, &self.stats).len();
                        self.library.track_index = (self.library.track_index + 10).min(count.saturating_sub(1));
                    }
                }
            }
            KeyCode::Enter => {
                if self.library.focused_panel == LibraryPanel::Tracks {
                    let visible_paths: Vec<PathBuf> = self.library
                        .visible_tracks(&self.collections, &filter_query, &self.stats)
                        .iter().map(|t| t.path.clone()).collect();
                    let idx = self.library.track_index;
                    if let Some(path) = visible_paths.get(idx).cloned() {
                        self.queue.clear();
                        let audio_paths: Vec<PathBuf> = visible_paths.iter()
                            .filter(|p| matches_audio_extension(p))
                            .cloned().collect();
                        let play_idx = audio_paths.iter().position(|p| p == &path).unwrap_or(0);
                        for p in &audio_paths {
                            self.queue.add(p.clone());
                        }
                        self.queue.current_index = Some(play_idx);
                        self.queue.shuffle_items();
                        self.audio.play(path);
                        self.sync_queue_selection();
                    }
                }
            }
            KeyCode::Char(' ') => {
                if self.library.focused_panel == LibraryPanel::Tracks {
                    let visible_paths: Vec<PathBuf> = self.library
                        .visible_tracks(&self.collections, &filter_query, &self.stats)
                        .iter().map(|t| t.path.clone()).collect();
                    if let Some(path) = visible_paths.get(self.library.track_index).cloned()
                        && matches_audio_extension(&path) {
                            self.queue.add(path);
                        }
                } else {
                    self.toggle_playback();
                }
            }
            KeyCode::Char('e') => {
                if self.library.focused_panel == LibraryPanel::Tracks {
                    if !self.library.selected_tracks.is_empty() {
                        self.open_bulk_tag_editor();
                    } else {
                        self.open_tag_editor_for_selected();
                    }
                }
            }
            KeyCode::Char('m') => {
                if self.library.focused_panel == LibraryPanel::Tracks {
                    let now = std::time::Instant::now();
                    let visible_paths: Vec<PathBuf> = self.library
                        .visible_tracks(&self.collections, &filter_query, &self.stats)
                        .iter().map(|t| t.path.clone()).collect();
                    let current_path = visible_paths.get(self.library.track_index).cloned();
                    let is_new_mark_press = self.m_hold_start.is_none()
                        || current_path.as_ref() != self.m_hold_path.as_ref();

                    if is_new_mark_press {
                        // Toggle immediately. If the cursor moved since the previous m press,
                        // this starts a fresh hold window for the newly highlighted track.
                        if let Some(path) = current_path.clone() {
                            toggle_path_selection(&mut self.library.selected_tracks, path);
                        }
                        self.m_hold_start = Some(now);
                        self.m_last_press = Some(now);
                        self.m_hold_path = current_path;
                        self.m_select_all_triggered = false;
                        self.m_clear_all_triggered = false;
                    } else {
                        self.m_last_press = Some(now);
                        let elapsed = now.duration_since(self.m_hold_start.unwrap());
                        if self.m_select_all_triggered && !self.m_clear_all_triggered
                            && elapsed >= std::time::Duration::from_secs(3)
                        {
                            // Held 3s — clear all selection
                            self.library.selected_tracks.clear();
                            self.m_clear_all_triggered = true;
                        } else if !self.m_select_all_triggered
                            && elapsed >= std::time::Duration::from_secs(2)
                        {
                            // Held 2s — select all visible tracks
                            let filter_query = if self.search.active { self.search.query.clone() } else { String::new() };
                            let paths: Vec<PathBuf> = self.library
                                .visible_tracks(&self.collections, &filter_query, &self.stats)
                                .iter().map(|t| t.path.clone()).collect();
                            for p in paths {
                                self.library.selected_tracks.insert(p);
                            }
                            self.m_select_all_triggered = true;
                        }
                    }
                }
            }
            KeyCode::Char('E') => {
                if self.library.focused_panel == LibraryPanel::Tracks
                    && !self.library.selected_tracks.is_empty()
                {
                    self.open_bulk_tag_editor();
                }
            }
            KeyCode::Char('a') => {
                if self.library.focused_panel == LibraryPanel::Tracks {
                    let visible_paths: Vec<PathBuf> = self.library
                        .visible_tracks(&self.collections, &filter_query, &self.stats)
                        .iter().map(|t| t.path.clone()).collect();
                    if let Some(path) = visible_paths.get(self.library.track_index).cloned() {
                        self.library_pending_add_paths = vec![path];
                        self.selected_add_collection_index = 0;
                        self.input_mode = InputMode::AddToCollectionList;
                    }
                }
            }
            KeyCode::Char('N') => {
                if self.library.focused_panel == LibraryPanel::Playlists {
                    self.input_mode = InputMode::CreateCollection;
                    self.input_clear();
                }
            }
            KeyCode::Char('D') => {
                if self.library.focused_panel == LibraryPanel::Playlists {
                    let names = LibraryState::playlist_names(&self.collections);
                    if self.library.playlist_index > 0
                        && let Some(name) = names.get(self.library.playlist_index).cloned()
                            && LibraryState::smart_playlist_name(self.library.playlist_index, &self.collections).is_none() {
                                self.pending_delete_playlist = Some(name);
                                self.input_mode = InputMode::ConfirmDeletePlaylist;
                            }
                }
            }
            KeyCode::Char('d') | KeyCode::Delete if self.library.focused_panel == LibraryPanel::Tracks => {
                let visible = self.library.visible_tracks(&self.collections, &filter_query, &self.stats);
                if let Some(track) = visible.get(self.library.track_index) {
                    self.pending_library_removal = Some(track.path.clone());
                    self.input_mode = InputMode::RemoveLibraryTrack;
                }
            }
            KeyCode::Char('x') => {
                if self.library.focused_panel == LibraryPanel::Tracks {
                    self.library_remove_from_playlist();
                }
            }
            KeyCode::Char('o') | KeyCode::Char('s')
                if LibraryState::smart_playlist_name(self.library.playlist_index, &self.collections) != Some(DUPLICATED_PLAYLIST) => {
                self.library.sort = self.library.sort.next();
                self.library.track_index = 0;
            }
            KeyCode::Char('R') => {
                if self.library.scan_state != ScanState::Scanning {
                    self.scan_library();
                    self.notification = Some(("Library scan started".to_string(), 40));
                }
            }
            KeyCode::Char('A') => self.open_music_folder_picker(),
            KeyCode::Char('F') => {
                self.manage_folders_index = 0;
                self.input_mode = InputMode::ManageMusicFolders;
            }
            KeyCode::Char('/') => {
                self.input_mode = InputMode::Search;
                self.search.active = true;
                self.search.query.clear();
            }
            KeyCode::Esc | KeyCode::Backspace => {
                if self.search.active {
                    self.search.active = false;
                    self.search.query.clear();
                    let q = String::new();
                    self.library.clamp_track_index(&self.collections, &q, &self.stats);
                }
            }
            KeyCode::Char('p') | KeyCode::Char('P') => { self.toggle_playback(); }
            KeyCode::Char('n') => {
                let shuffle = { let s = self.audio.shared_state.lock().unwrap(); s.shuffle };
                if self.is_queue_search_active() {
                    if let Some(p) = self.next_search_result() { self.audio.play(p); self.sync_queue_selection(); }
                } else if let Some(p) = self.queue.next(shuffle) { self.audio.play(p); self.sync_queue_selection(); }
            }
            KeyCode::Char('b') => {
                let shuffle = { let s = self.audio.shared_state.lock().unwrap(); s.shuffle };
                if self.is_queue_search_active() {
                    if let Some(p) = self.prev_search_result() { self.audio.play(p); self.sync_queue_selection(); }
                } else if let Some(p) = self.queue.prev(shuffle) { self.audio.play(p); self.sync_queue_selection(); }
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                let v = { let s = self.audio.shared_state.lock().unwrap(); s.volume };
                let nv = v.saturating_add(5).min(100);
                self.audio.set_volume(nv);
                self.config.default_volume = nv;
                let _ = self.config.save();
            }
            KeyCode::Char('-') => {
                let v = { let s = self.audio.shared_state.lock().unwrap(); s.volume };
                let nv = v.saturating_sub(5);
                self.audio.set_volume(nv);
                self.config.default_volume = nv;
                let _ = self.config.save();
            }
            KeyCode::Char('r') => {
                let nr = {
                    let mut s = self.audio.shared_state.lock().unwrap();
                    s.repeat = match s.repeat {
                        RepeatMode::Off => RepeatMode::All,
                        RepeatMode::All => RepeatMode::One,
                        RepeatMode::One => RepeatMode::Off,
                    };
                    s.repeat
                };
                self.config.repeat = nr;
                let _ = self.config.save();
            }
            KeyCode::Char('z') => {
                let ns = {
                    let mut s = self.audio.shared_state.lock().unwrap();
                    s.shuffle = !s.shuffle;
                    s.shuffle
                };
                if ns { self.queue.shuffle_items(); }
                self.sync_queue_selection();
                self.config.shuffle = ns;
                let _ = self.config.save();
            }
            KeyCode::Char('H') => self.seek_relative(-5),
            KeyCode::Char('L') => self.seek_relative(5),
            _ => {}
        }
    }

    fn open_tag_editor_for_selected(&mut self) {
        let filter_query = if self.search.active { self.search.query.clone() } else { String::new() };
        let visible: Vec<LibraryTrack> = self.library
            .visible_tracks(&self.collections, &filter_query, &self.stats)
            .iter().map(|t| (*t).clone()).collect();
        let track_list: Vec<PathBuf> = visible.iter().map(|t| t.path.clone()).collect();
        let idx = self.library.track_index;
        if let Some(track) = visible.get(idx) {
            let editor = TagEditorState {
                path: track.path.clone(),
                fields: [
                    track.title.clone().unwrap_or_default(),
                    track.artist.clone().unwrap_or_default(),
                    track.album.clone().unwrap_or_default(),
                    track.track.map(|n| n.to_string()).unwrap_or_default(),
                    track.year.map(|n| n.to_string()).unwrap_or_default(),
                    track.genre.clone().unwrap_or_default(),
                ],
                active_field: 0,
                cursor_pos: 0,
                dirty: false,
                save_result: None,
                track_list,
                track_list_idx: idx,
            };
            self.library.tag_editor = Some(editor);
        }
    }

    fn navigate_tag_editor(&mut self, delta: i64) {
        // Save dirty state first
        if self.library.tag_editor.as_ref().map(|e| e.dirty).unwrap_or(false) {
            self.do_write_tags();
        }

        let (track_list, current_idx, active_field) = match self.library.tag_editor {
            Some(ref ed) => (ed.track_list.clone(), ed.track_list_idx, ed.active_field),
            None => return,
        };

        let new_idx = if delta > 0 {
            current_idx + 1
        } else {
            current_idx.saturating_sub(1)
        };

        if new_idx == current_idx || new_idx >= track_list.len() { return; }

        let path = track_list[new_idx].clone();
        if let Some(track) = self.library.tracks.iter().find(|t| t.path == path).cloned() {
            let editor = TagEditorState {
                path: track.path.clone(),
                fields: [
                    track.title.clone().unwrap_or_default(),
                    track.artist.clone().unwrap_or_default(),
                    track.album.clone().unwrap_or_default(),
                    track.track.map(|n| n.to_string()).unwrap_or_default(),
                    track.year.map(|n| n.to_string()).unwrap_or_default(),
                    track.genre.clone().unwrap_or_default(),
                ],
                active_field,
                cursor_pos: 0,
                dirty: false,
                save_result: None,
                track_list,
                track_list_idx: new_idx,
            };
            self.library.tag_editor = Some(editor);
            self.library.track_index = new_idx;
        }
    }

    fn open_bulk_tag_editor(&mut self) {
        let filter_query = if self.search.active { self.search.query.clone() } else { String::new() };
        let visible: Vec<LibraryTrack> = self.library
            .visible_tracks(&self.collections, &filter_query, &self.stats)
            .iter().map(|t| (*t).clone()).collect();

        // Collect selected paths that are in the visible list
        let paths: Vec<PathBuf> = visible.iter()
            .filter(|t| self.library.selected_tracks.contains(&t.path))
            .map(|t| t.path.clone())
            .collect();

        if paths.is_empty() { return; }

        self.library.bulk_tag_editor = Some(BulkTagEditorState {
            paths,
            fields: Default::default(),
            active_field: 0,
            cursor_pos: 0,
            dirty: false,
            save_result: None,
        });
    }

    fn do_write_bulk_tags(&mut self) {
        if self.bulk_tag_progress.is_some() {
            return;
        }

        let editor = match self.library.bulk_tag_editor.as_mut() {
            Some(e) => e,
            None => return,
        };
        editor.save_result = None;

        let paths = editor.paths.clone();
        let fields = editor.fields.clone();
        if paths.is_empty() {
            return;
        }

        let progress = Arc::new(Mutex::new(BulkTagProgress {
            total: paths.len(),
            done: 0,
            ok_count: 0,
            first_error: None,
            succeeded_paths: Vec::new(),
            fields: fields.clone(),
            finished: false,
        }));
        self.bulk_tag_progress = Some(progress.clone());

        thread::spawn(move || {
            for path in paths {
                match write_bulk_tag_to_path(&path, &fields) {
                Ok(()) => {
                    let mut p = progress.lock().unwrap();
                    p.ok_count += 1;
                    p.done += 1;
                    p.succeeded_paths.push(path);
                }
                Err(e) => {
                    let mut p = progress.lock().unwrap();
                    p.done += 1;
                    if p.first_error.is_none() {
                        let fname = path.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("?");
                        p.first_error = Some(format!("{}: {}", fname, e));
                    }
                }
            }
            }
            progress.lock().unwrap().finished = true;
        });
    }

    fn poll_bulk_tag_progress(&mut self) {
        let finished = self.bulk_tag_progress.as_ref().and_then(|progress| {
            let progress = progress.lock().unwrap();
            if progress.finished {
                Some(progress.clone())
            } else {
                None
            }
        });

        let Some(progress) = finished else {
            return;
        };
        self.bulk_tag_progress = None;

        for path in &progress.succeeded_paths {
            if let Some(t) = self.library.tracks.iter_mut().find(|t| &t.path == path) {
                if !progress.fields[0].is_empty() { t.artist = Some(progress.fields[0].clone()); }
                if !progress.fields[1].is_empty() { t.album = Some(progress.fields[1].clone()); }
                if !progress.fields[2].is_empty() { t.track = progress.fields[2].parse::<u32>().ok(); }
                if !progress.fields[3].is_empty() { t.year = progress.fields[3].parse::<u32>().ok(); }
                if !progress.fields[4].is_empty() { t.genre = Some(progress.fields[4].clone()); }
            }
        }

        self.library.invalidate_playlist_data();
        let err_count = progress.total - progress.ok_count;
        let msg = if let Some(ref first_error) = progress.first_error {
            if progress.ok_count > 0 {
                format!(
                    "Saved {}/{} — error: {}",
                    progress.ok_count, progress.total, first_error
                )
            } else {
                format!("Failed: {}", first_error)
            }
        } else {
            format!("✓ Saved {} tracks", progress.ok_count)
        };

        if err_count == 0 {
            self.library.selected_tracks.clear();
        }

        if let Some(ref mut editor) = self.library.bulk_tag_editor {
            editor.save_result = Some(msg);
        }
    }

    fn do_write_tags(&mut self) {
        if let Some(ref mut editor) = self.library.tag_editor {
            write_tags(editor);
        }
        // Update in-memory track on success
        if let Some(ref editor) = self.library.tag_editor
            && matches!(&editor.save_result, Some(Ok(()))) {
                let path = editor.path.clone();
                let new_title = editor.fields[0].clone();
                let new_artist = editor.fields[1].clone();
                let new_album = editor.fields[2].clone();
                let new_track = editor.fields[3].parse::<u32>().ok();
                let new_year = editor.fields[4].parse::<u32>().ok();
                let new_genre = editor.fields[5].clone();
                if let Some(t) = self.library.tracks.iter_mut().find(|t| t.path == path) {
                    t.title = if new_title.is_empty() { None } else { Some(new_title) };
                    t.artist = if new_artist.is_empty() { None } else { Some(new_artist) };
                    t.album = if new_album.is_empty() { None } else { Some(new_album) };
                    t.track = new_track;
                    t.year = new_year;
                    t.genre = if new_genre.is_empty() { None } else { Some(new_genre) };
                    self.library.invalidate_playlist_data();
                }
            }
    }

    fn handle_library_removal_key(&mut self, key: KeyEvent) {
        let remove_file = match key.code {
            KeyCode::Char('h') => false,
            KeyCode::Char('t') => true,
            KeyCode::Esc => {
                self.pending_library_removal = None;
                self.input_mode = InputMode::Normal;
                return;
            }
            _ => return,
        };
        let Some(path) = self.pending_library_removal.take() else {
            self.input_mode = InputMode::Normal;
            return;
        };
        self.input_mode = InputMode::Normal;

        let result = if remove_file {
            trash_library_file(&path)
        } else {
            let mut config = self.config.clone();
            if !config.hidden_library_tracks.contains(&path) {
                config.hidden_library_tracks.push(path.clone());
            }
            config.save().map(|()| self.config = config)
        };
        if let Err(error) = result {
            self.notification = Some((format!("Could not remove track: {error}"), 100));
            return;
        }

        if remove_file {
            if let Some(index) = self.queue.items.iter().position(|item| *item == path) {
                self.remove_queue_item(index);
            }
            self.queue_selected_paths.remove(&path);
            self.browser.selected_paths.remove(&path);
            self.browser.refresh();
        }
        let query = if self.search.active { &self.search.query } else { "" };
        let previous_paths = self.library.visible_track_paths(&self.collections, query, &self.stats);
        self.library.remove_track(&path);
        self.library.restore_track_index(&previous_paths, &self.collections, query, &self.stats);
        self.scan_library();
        let message = if remove_file { LIBRARY_FILE_REMOVED } else { "Track hidden from the Library" };
        self.notification = Some((message.to_owned(), 65));
    }

    fn library_remove_from_playlist(&mut self) {
        let filter_query = if self.search.active { self.search.query.clone() } else { String::new() };
        let names = LibraryState::playlist_names(&self.collections);
        if self.library.playlist_index == 0 {
            return;
        }
        if let Some(playlist_name) = names.get(self.library.playlist_index).cloned() {
            if LibraryState::smart_playlist_name(self.library.playlist_index, &self.collections).is_some() {
                return;
            }
            let visible_paths: Vec<PathBuf> = self.library
                .visible_tracks(&self.collections, &filter_query, &self.stats)
                .iter().map(|t| t.path.clone()).collect();
            if let Some(path) = visible_paths.get(self.library.track_index).cloned() {
                self.collections.remove_from_collection(&playlist_name, &path);
                let q = filter_query;
                self.library.clamp_track_index(&self.collections, &q, &self.stats);
            }
        }
    }

    fn handle_bulk_tag_edit_key(&mut self, key: KeyEvent) {
        if self.library.bulk_tag_editor.is_none() {
            self.input_mode = InputMode::Normal;
            return;
        }
        if self.bulk_tag_progress.is_some() {
            self.input_mode = InputMode::Normal;
            return;
        }
        // Ctrl+S saves from anywhere in edit mode
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
            self.input_mode = InputMode::Normal;
            self.do_write_bulk_tags();
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Tab => {
                if let Some(ref mut ed) = self.library.bulk_tag_editor {
                    ed.active_field = (ed.active_field + 1) % 5;
                    ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                }
                // Stay in BulkTagEdit mode so typing continues on the next field
            }
            KeyCode::BackTab => {
                if let Some(ref mut ed) = self.library.bulk_tag_editor {
                    ed.active_field = if ed.active_field == 0 { 4 } else { ed.active_field - 1 };
                    ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                }
                // Stay in BulkTagEdit mode
            }
            KeyCode::Left => {
                if let Some(ref mut ed) = self.library.bulk_tag_editor
                    && ed.cursor_pos > 0 { ed.cursor_pos -= 1; }
            }
            KeyCode::Right => {
                if let Some(ref mut ed) = self.library.bulk_tag_editor {
                    let len = ed.fields[ed.active_field].chars().count();
                    if ed.cursor_pos < len { ed.cursor_pos += 1; }
                }
            }
            KeyCode::Home => {
                if let Some(ref mut ed) = self.library.bulk_tag_editor { ed.cursor_pos = 0; }
            }
            KeyCode::End => {
                if let Some(ref mut ed) = self.library.bulk_tag_editor {
                    ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                }
            }
            KeyCode::Backspace => {
                if let Some(ref mut ed) = self.library.bulk_tag_editor {
                    let pos = ed.cursor_pos;
                    if pos > 0 {
                        let field = &mut ed.fields[ed.active_field];
                        let byte_pos = field.char_indices().nth(pos - 1).map(|(i, _)| i).unwrap_or(0);
                        field.remove(byte_pos);
                        ed.cursor_pos -= 1;
                        ed.dirty = true;
                    }
                }
            }
            KeyCode::Delete => {
                if let Some(ref mut ed) = self.library.bulk_tag_editor {
                    let pos = ed.cursor_pos;
                    let field = &mut ed.fields[ed.active_field];
                    let len = field.chars().count();
                    if pos < len {
                        let byte_pos = field.char_indices().nth(pos).map(|(i, _)| i).unwrap_or(field.len());
                        field.remove(byte_pos);
                        ed.dirty = true;
                    }
                }
            }
            KeyCode::Char(c) => {
                if let Some(ref mut ed) = self.library.bulk_tag_editor {
                    let pos = ed.cursor_pos;
                    let field = &mut ed.fields[ed.active_field];
                    let byte_pos = field.char_indices().nth(pos).map(|(i, _)| i).unwrap_or(field.len());
                    field.insert(byte_pos, c);
                    ed.cursor_pos += 1;
                    ed.dirty = true;
                }
            }
            _ => {}
        }
    }

    fn handle_tag_edit_key(&mut self, key: KeyEvent) {
        if self.library.tag_editor.is_none() {
            self.input_mode = InputMode::Normal;
            return;
        }
        match key.code {
            KeyCode::Enter | KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Tab => {
                if let Some(ref mut ed) = self.library.tag_editor {
                    ed.active_field = (ed.active_field + 1) % 6;
                    ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                }
            }
            KeyCode::BackTab => {
                if let Some(ref mut ed) = self.library.tag_editor {
                    ed.active_field = if ed.active_field == 0 { 5 } else { ed.active_field - 1 };
                    ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                }
            }
            KeyCode::Left => {
                if let Some(ref mut ed) = self.library.tag_editor
                    && ed.cursor_pos > 0 { ed.cursor_pos -= 1; }
            }
            KeyCode::Right => {
                if let Some(ref mut ed) = self.library.tag_editor {
                    let len = ed.fields[ed.active_field].chars().count();
                    if ed.cursor_pos < len { ed.cursor_pos += 1; }
                }
            }
            KeyCode::Home => {
                if let Some(ref mut ed) = self.library.tag_editor { ed.cursor_pos = 0; }
            }
            KeyCode::End => {
                if let Some(ref mut ed) = self.library.tag_editor {
                    ed.cursor_pos = ed.fields[ed.active_field].chars().count();
                }
            }
            KeyCode::Backspace => {
                if let Some(ref mut ed) = self.library.tag_editor {
                    let pos = ed.cursor_pos;
                    if pos > 0 {
                        let field = &mut ed.fields[ed.active_field];
                        let byte_pos = field.char_indices().nth(pos - 1).map(|(i, _)| i).unwrap_or(0);
                        field.remove(byte_pos);
                        ed.cursor_pos -= 1;
                        ed.dirty = true;
                    }
                }
            }
            KeyCode::Delete => {
                if let Some(ref mut ed) = self.library.tag_editor {
                    let pos = ed.cursor_pos;
                    let field = &mut ed.fields[ed.active_field];
                    let len = field.chars().count();
                    if pos < len {
                        let byte_pos = field.char_indices().nth(pos).map(|(i, _)| i).unwrap_or(field.len());
                        field.remove(byte_pos);
                        ed.dirty = true;
                    }
                }
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input_mode = InputMode::Normal;
                self.navigate_tag_editor(1);
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input_mode = InputMode::Normal;
                self.navigate_tag_editor(-1);
            }
            KeyCode::Char(c) => {
                if let Some(ref mut ed) = self.library.tag_editor {
                    let pos = ed.cursor_pos;
                    let field = &mut ed.fields[ed.active_field];
                    let byte_pos = field.char_indices().nth(pos).map(|(i, _)| i).unwrap_or(field.len());
                    field.insert(byte_pos, c);
                    ed.cursor_pos += 1;
                    ed.dirty = true;
                }
            }
            _ => {}
        }
    }

    fn handle_confirm_delete_playlist_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                if let Some(name) = self.pending_delete_playlist.take() {
                    self.collections.delete_collection(&name);
                    self.library.clamp_playlist_index(&self.collections);
                    self.library.track_index = 0;
                }
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.pending_delete_playlist = None;
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
    }

    fn handle_manage_folders_key(&mut self, key: KeyEvent) {
        let len = self.config.music_folders.len();
        match key.code {
            KeyCode::Char('a') | KeyCode::Char('A') => self.open_music_folder_picker(),
            KeyCode::Char('r') if !self.config.hidden_library_tracks.is_empty() => {
                let mut config = self.config.clone();
                config.hidden_library_tracks.clear();
                match config.save() {
                    Ok(()) => {
                        self.config = config;
                        self.scan_library();
                        self.notification = Some(("Hidden tracks restored; scanning Library".into(), 65));
                        self.input_mode = InputMode::Normal;
                    }
                    Err(error) => self.notification = Some((format!("Could not restore tracks: {error}"), 100)),
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.manage_folders_index > 0 {
                    self.manage_folders_index -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if len > 0 && self.manage_folders_index + 1 < len {
                    self.manage_folders_index += 1;
                }
            }
            KeyCode::Char('d') | KeyCode::Char('x') => {
                if len > 0 && self.manage_folders_index < len {
                    self.config.remove_music_folder_at(self.manage_folders_index);
                    if self.manage_folders_index >= self.config.music_folders.len()
                        && self.manage_folders_index > 0
                    {
                        self.manage_folders_index -= 1;
                    }
                    self.restart_library_watcher();
                    self.scan_library();
                }
            }
            KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
    }

    // ── Library Healer ────────────────────────────────────────────────────────

    fn handle_healer_key(&mut self, key: KeyEvent) {
        match self.healer.screen {
            HealerScreen::Menu     => self.handle_healer_menu_key(key),
            HealerScreen::SyncProfiles => self.handle_sync_profiles_key(key),
            HealerScreen::Scanning => self.handle_healer_scanning_key(key),
            HealerScreen::Report   => self.handle_healer_report_key(key),
            HealerScreen::FileList => self.handle_healer_list_key(key),
            HealerScreen::Preview  => self.handle_healer_preview_key(key),
            HealerScreen::Editor   => self.handle_healer_editor_key(key),
        }
    }

    fn handle_healer_menu_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') => {
                self.refresh_sync_profiles();
                self.healer.screen = HealerScreen::SyncProfiles;
            }
            KeyCode::Char('1') | KeyCode::Esc => {
                self.screen = AppScreen::Browser;
            }
            KeyCode::Char('2') => {
                self.screen = AppScreen::Queue;
                self.queue_selected_index = 0;
                self.sync_queue_selection();
            }
            KeyCode::Char('3') => {
                self.screen = AppScreen::Library;
                if self.library.scan_state == ScanState::Idle {
                    self.scan_library();
                }
            }
            KeyCode::Char('s') | KeyCode::Enter => {
                if self.healer.scan_state != HealScanState::Scanning {
                    self.healer_start_scan_library();
                }
            }
            KeyCode::Char('r') => {
                if self.healer.report.is_some() {
                    self.healer.screen = HealerScreen::Report;
                }
            }
            KeyCode::Char('f')
                if !self.healer.files.is_empty() => {
                    self.healer.list_idx = 0;
                    self.healer.screen = HealerScreen::FileList;
                }
            _ => {}
        }
    }

    fn handle_healer_scanning_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            self.healer.screen = HealerScreen::Menu;
        }
    }

    fn handle_healer_report_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.healer.screen = HealerScreen::Menu;
            }
            KeyCode::Char('1') => {
                self.screen = AppScreen::Browser;
            }
            KeyCode::Char('2') => {
                self.screen = AppScreen::Queue;
                self.queue_selected_index = 0;
                self.sync_queue_selection();
            }
            KeyCode::Char('3') => {
                self.screen = AppScreen::Library;
            }
            KeyCode::Enter | KeyCode::Char('f') => {
                if !self.healer.files.is_empty() {
                    self.healer.list_idx = 0;
                    self.healer.list_state.select(Some(0));
                    self.healer.screen = HealerScreen::FileList;
                }
            }
            KeyCode::Char('s') => {
                self.healer_start_scan_library();
            }
            _ => {}
        }
    }

    fn handle_healer_list_key(&mut self, key: KeyEvent) {
        // When search is active, route input to the search query
        if self.healer.search_active {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    self.healer.search_active = false;
                }
                KeyCode::Backspace => {
                    self.healer.search_query.pop();
                    self.healer.list_idx = 0;
                    self.healer.list_state.select(Some(0));
                }
                KeyCode::Char(c) => {
                    self.healer.search_query.push(c);
                    self.healer.list_idx = 0;
                    self.healer.list_state.select(Some(0));
                }
                _ => {}
            }
            return;
        }

        let file_count = self.healer.filtered_indices().len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if !self.healer.search_query.is_empty() {
                    self.healer.search_query.clear();
                    self.healer.list_idx = 0;
                    self.healer.list_state.select(Some(0));
                } else {
                    self.healer.screen = HealerScreen::Report;
                }
            }
            KeyCode::Char('/') => {
                self.healer.search_active = true;
            }
            KeyCode::Char('1') => { self.screen = AppScreen::Browser; }
            KeyCode::Char('2') => {
                self.screen = AppScreen::Queue;
                self.queue_selected_index = 0;
                self.sync_queue_selection();
            }
            KeyCode::Char('3') => { self.screen = AppScreen::Library; }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.healer.list_idx > 0 {
                    self.healer.list_idx -= 1;
                    self.healer.list_state.select(Some(self.healer.list_idx));
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if file_count > 0 && self.healer.list_idx + 1 < file_count {
                    self.healer.list_idx += 1;
                    self.healer.list_state.select(Some(self.healer.list_idx));
                }
            }
            KeyCode::PageUp => {
                self.healer.list_idx = self.healer.list_idx.saturating_sub(10);
                self.healer.list_state.select(Some(self.healer.list_idx));
            }
            KeyCode::PageDown => {
                if file_count > 0 {
                    self.healer.list_idx = (self.healer.list_idx + 10).min(file_count - 1);
                    self.healer.list_state.select(Some(self.healer.list_idx));
                }
            }
            KeyCode::Enter => {
                self.healer.match_idx = 0;
                self.healer.screen = HealerScreen::Preview;
            }
            KeyCode::Char('l') => {
                self.healer_start_lookup();
            }
            KeyCode::Char('e') => {
                self.healer.load_editor_from_original();
                self.healer.screen = HealerScreen::Editor;
            }
            KeyCode::Char('s') => {
                if let Some(f) = self.healer.current_file_mut() {
                    f.status = HealStatus::Skipped;
                }
            }
            _ => {}
        }
    }

    fn handle_healer_preview_key(&mut self, key: KeyEvent) {
        let match_count = self.healer.current_file().map(|f| f.matches.len()).unwrap_or(0);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.healer.screen = HealerScreen::FileList;
            }
            KeyCode::Left | KeyCode::Char('h') => {
                if self.healer.match_idx > 0 { self.healer.match_idx -= 1; }
            }
            KeyCode::Right | KeyCode::Char('m') => {
                if match_count > 0 && self.healer.match_idx + 1 < match_count {
                    self.healer.match_idx += 1;
                }
            }
            KeyCode::Enter | KeyCode::Char('a') => {
                self.healer_apply_match();
            }
            KeyCode::Char('e') => {
                self.healer.load_editor_from_match();
                self.healer.screen = HealerScreen::Editor;
            }
            KeyCode::Char('s') => {
                if let Some(f) = self.healer.current_file_mut() {
                    f.status = HealStatus::Skipped;
                }
                self.healer.screen = HealerScreen::FileList;
            }
            KeyCode::Char('L') => {
                self.healer_start_lookup();
            }
            _ => {}
        }
    }

    fn handle_healer_editor_key(&mut self, key: KeyEvent) {
        if self.healer.edit_typing {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    self.healer.edit_typing = false;
                }
                KeyCode::Char(c) => {
                    let idx = self.healer.edit_field_idx;
                    let cursor = self.healer.edit_cursor;
                    self.healer.edit_fields[idx].insert(cursor, c);
                    self.healer.edit_cursor += 1;
                }
                KeyCode::Backspace => {
                    let idx = self.healer.edit_field_idx;
                    let cursor = self.healer.edit_cursor;
                    if cursor > 0 {
                        self.healer.edit_fields[idx].remove(cursor - 1);
                        self.healer.edit_cursor -= 1;
                    }
                }
                KeyCode::Left  => { if self.healer.edit_cursor > 0 { self.healer.edit_cursor -= 1; } }
                KeyCode::Right => {
                    let len = self.healer.edit_fields[self.healer.edit_field_idx].chars().count();
                    if self.healer.edit_cursor < len { self.healer.edit_cursor += 1; }
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc => { self.healer.screen = HealerScreen::Preview; }
            KeyCode::Tab | KeyCode::Down | KeyCode::Char('j') => {
                self.healer.edit_field_idx = (self.healer.edit_field_idx + 1) % 8;
                self.healer.edit_cursor = self.healer.edit_fields[self.healer.edit_field_idx].chars().count();
            }
            KeyCode::BackTab | KeyCode::Up | KeyCode::Char('k') => {
                self.healer.edit_field_idx = if self.healer.edit_field_idx == 0 { 7 } else { self.healer.edit_field_idx - 1 };
                self.healer.edit_cursor = self.healer.edit_fields[self.healer.edit_field_idx].chars().count();
            }
            KeyCode::Enter => { self.healer.edit_typing = true; }
            KeyCode::Char('w') | KeyCode::Char('s') => {
                let m = self.healer.editor_as_match();
                self.healer_apply_match_data(m);
            }
            _ => {}
        }
    }

    fn healer_start_scan_library(&mut self) {
        let dirs: Vec<std::path::PathBuf> = self.config.music_folders.iter()
            .map(|f| crate::config::resolve_path(f))
            .collect();
        let mut paths = Vec::new();
        for dir in dirs {
            if !dir.is_dir() { continue; }
            for entry in walkdir::WalkDir::new(&dir)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .flatten()
            {
                let p = entry.path();
                if p.is_file() && crate::search::matches_audio_extension(p) {
                    paths.push(p.to_path_buf());
                }
            }
        }
        self.healer_start_scan_paths(paths);
    }

    fn healer_start_scan_paths(&mut self, paths: Vec<std::path::PathBuf>) {
        let slot: std::sync::Arc<std::sync::Mutex<Option<Vec<crate::healer::HealerFile>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        self.healer.pending_scan = Some(slot.clone());
        self.healer.scan_state = HealScanState::Scanning;
        self.healer.screen = HealerScreen::Scanning;
        let progress = self.healer.scan_progress.clone();
        pipeline::scan_files(paths, progress, slot);
    }

    fn healer_start_lookup(&mut self) {
        if self.healer.lookup_state == HealLookupState::Searching { return; }
        let file = match self.healer.current_file() { Some(f) => f, None => return };
        let title   = file.original.title.clone().unwrap_or_default();
        let artist  = file.original.artist.clone().unwrap_or_default();
        let path    = file.path.clone();
        let api_key = self.config.acoustid_api_key.clone().unwrap_or_default();

        let slot: std::sync::Arc<std::sync::Mutex<Option<Vec<crate::healer::HealMatch>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        self.healer.pending_lookup = Some(slot.clone());
        self.healer.lookup_state = HealLookupState::Searching;

        std::thread::spawn(move || {
            let mut all_matches = Vec::new();
            let mb = musicbrainz::search_recording(&title, &artist);
            all_matches.extend(mb);
            if !api_key.is_empty()
                && let Some(fp) = fingerprint::compute(&path) {
                    all_matches.extend(fingerprint::lookup(&fp, &api_key));
                }
            all_matches.sort_by_key(|a| std::cmp::Reverse(a.confidence));
            *slot.lock().unwrap() = Some(all_matches);
        });
    }

    fn healer_apply_match(&mut self) {
        let (path, m, original) = match self.healer.current_file() {
            Some(f) => {
                let m = match f.matches.get(self.healer.match_idx) {
                    Some(m) => m.clone(),
                    None => return,
                };
                (f.path.clone(), m, f.original.clone())
            }
            None => return,
        };
        self.healer_apply_match_at(path, m, original);
    }

    fn healer_apply_match_data(&mut self, m: crate::healer::HealMatch) {
        let (path, original) = match self.healer.current_file() {
            Some(f) => (f.path.clone(), f.original.clone()),
            None => return,
        };
        self.healer_apply_match_at(path, m, original);
    }

    fn healer_apply_match_at(&mut self, path: std::path::PathBuf, m: crate::healer::HealMatch, original: crate::healer::TagSnapshot) {
        match pipeline::apply_match(&path, &m, &mut self.healer_backup, &original) {
            Ok(()) => {
                // Patch the in-memory library track so the UI reflects the new tags immediately
                if let Some(track) = self.library.tracks.iter_mut().find(|t| t.path == path) {
                    if let Some(ref v) = m.tags.title  { track.title  = Some(v.clone()); }
                    if let Some(ref v) = m.tags.artist { track.artist = Some(v.clone()); }
                    if let Some(ref v) = m.tags.album  { track.album  = Some(v.clone()); }
                    if let Some(ref v) = m.tags.genre  { track.genre  = Some(v.clone()); }
                    if let Some(v) = m.tags.year       { track.year   = Some(v); }
                    if let Some(v) = m.tags.track      { track.track  = Some(v); }
                }
                self.library.invalidate_playlist_data();
                // Remove the now-fixed file from the healer list
                if let Some(actual_idx) = self.healer.current_file_index() {
                    self.healer.files.remove(actual_idx);
                }
                let new_visible = self.healer.filtered_indices().len();
                if new_visible == 0 {
                    self.healer.list_idx = 0;
                    self.healer.list_state.select(None);
                } else {
                    if self.healer.list_idx >= new_visible {
                        self.healer.list_idx = new_visible - 1;
                    }
                    self.healer.list_state.select(Some(self.healer.list_idx));
                }
                self.notification = Some(("Tags applied successfully".to_string(), 40));
                self.healer.screen = HealerScreen::FileList;
            }
            Err(e) => {
                self.notification = Some((format!("Healer: {}", e), 80));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn mock_audio(app: &mut App) -> std::sync::mpsc::Receiver<crate::audio::AudioCommand> {
        let snapshot = app.audio.shared_state.lock().unwrap().clone();
        let (command_tx, rx) = channel();
        app.audio = AudioEngine { command_tx, shared_state: Arc::new(Mutex::new(snapshot)) };
        rx
    }

    #[test]
    fn healer_sync_profiles_manage_saved_folders() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("destination");
        std::fs::create_dir(&destination).unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_key(key(KeyCode::Char('6')));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.healer.screen, HealerScreen::SyncProfiles);
        app.handle_key(key(KeyCode::Char('n')));
        app.input_value = format!("stash-profile-test-{}", std::process::id());
        app.handle_key(key(KeyCode::Enter));
        let picker = app.dest_browser.as_mut().unwrap();
        picker.current_dir = root.path().to_owned();
        picker.dir_index = 0;
        picker.loading = false;
        app.handle_key(key(KeyCode::Enter));
        app.dest_browser.as_mut().unwrap().current_dir = destination.clone();
        app.confirm_transfer_destination();
        let name = format!("stash-profile-test-{}", std::process::id());
        app.sync_profile_index = app.sync_profiles.iter().position(|(profile_name, _)| profile_name == &name).unwrap();
        assert_eq!(app.sync_profiles[app.sync_profile_index].1.destination, destination);
        app.handle_key(key(KeyCode::Char('e')));
        app.handle_key(key(KeyCode::Char('L')));
        app.dest_browser.as_mut().unwrap().current_dir = destination;
        app.confirm_transfer_destination();
        assert!(matches!(app.sync_profiles[app.sync_profile_index].1.source, crate::sync::Source::Library));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.sync_profiles.iter().any(|(profile_name, _)| profile_name == &name));
    }

    #[test]
    fn sync_progress_can_hide_reopen_and_cancel() {
        let (tx, _rx) = channel();
        let mut app = App::new(tx, None, None);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let (_worker, updates) = channel();
        app.sync_dialog = Some(SyncDialog::Transferring(updates, "2/5".into()));
        app.input_mode = InputMode::Sync;
        app.sync_description = "music library to phone";
        app.handle_key(key(KeyCode::Char('t')));
        assert!(app.sync_cancel.trusts_existing());
        app.handle_key(key(KeyCode::Char('h')));
        assert!(app.sync_hidden);
        assert_eq!(app.input_mode, InputMode::Normal);
        app.handle_key(key(KeyCode::F(8)));
        assert!(!app.sync_hidden);
        assert_eq!(app.input_mode, InputMode::Sync);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.sync_cancel.stopped());
    }

    #[test]
    fn interactive_sync_previews_before_copying() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(source.join("song.mp3"), b"music").unwrap();
        std::fs::write(destination.join("extra.mp3"), b"keep").unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(source), None);
        app.handle_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT));
        assert!(matches!(app.sync_source, Some(crate::sync::Source::Folder(_))));
        app.dest_browser.as_mut().unwrap().current_dir = destination.clone();
        app.confirm_transfer_destination();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while matches!(app.sync_dialog, Some(SyncDialog::Planning(_))) {
            assert!(std::time::Instant::now() < deadline);
            app.poll_sync();
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(matches!(app.sync_dialog, Some(SyncDialog::Preview(ref plan)) if plan.len() == 1));
        assert!(!destination.join("song.mp3").exists());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        while matches!(app.sync_dialog, Some(SyncDialog::Transferring(..))) {
            assert!(std::time::Instant::now() < deadline);
            app.poll_sync();
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(std::fs::read(destination.join("song.mp3")).unwrap(), b"music");
        assert_eq!(std::fs::read(destination.join("extra.mp3")).unwrap(), b"keep");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.screen = AppScreen::Library;
        app.handle_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT));
        assert!(matches!(app.sync_source, Some(crate::sync::Source::Library)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.sync_source.is_none());
    }

    #[test]
    fn transfer_rate_excludes_time_spent_at_conflict_prompt() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut rate = TransferRate::default();
        rate.update(start, 0, false);
        rate.update(start + Duration::from_millis(500), 500, false);
        assert_eq!(rate.bytes_per_second, None);

        rate.update(start + Duration::from_secs(1), 1_000, false);
        assert_eq!(rate.bytes_per_second, Some(1_000.0));
        rate.update(start + Duration::from_secs(2), 1_000, true);
        rate.update(start + Duration::from_secs(30), 1_000, false);
        rate.update(start + Duration::from_secs(31), 2_000, false);
        assert_eq!(rate.bytes_per_second, Some(1_000.0));
    }

    #[test]
    fn mtp_picker_lists_unmounted_phone_and_opens_its_mount() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("phone");
        std::fs::create_dir(&path).unwrap();
        let mut picker = DestBrowserState::new(root.path().into(), Vec::new(), false, true);
        let (tx, rx) = channel();
        picker.phone_scan = Some(rx);
        tx.send(vec![crate::mtp::Phone {
            name: "Test phone".to_owned(),
            uri: "mtp://Test_Phone/".to_owned(),
        }]).unwrap();
        picker.poll_phones();
        assert!(matches!(&picker.quick_paths[0], (name, QuickTarget::Phone(uri))
            if name == "Test phone" && uri == "mtp://Test_Phone/"));

        let (tx, rx) = channel();
        picker.phone_mount = Some(rx);
        tx.send(Ok(path.clone())).unwrap();
        picker.poll_phones();
        assert_eq!(picker.current_dir, path);
        assert_eq!(picker.focus, DestBrowserFocus::Dirs);
        assert!(matches!(&picker.quick_paths[0].1, QuickTarget::Directory(mount) if *mount == path));
    }

    #[test]
    fn queue_selection_copies_marked_files_without_using_browser_selection() {
        let root = tempfile::tempdir().unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        let commands = mock_audio(&mut app);
        app.screen = AppScreen::Queue;
        app.queue.clear();
        let paths: Vec<PathBuf> = ["a.mp3", "b.mp3", "c.mp3"].iter().map(|name| root.path().join(name)).collect();
        for (index, path) in paths.iter().enumerate() { std::fs::write(path, format!("audio-{index}")).unwrap(); }
        app.queue.add_many(paths.clone());
        app.queue.shuffle_indices = vec![2,0,1];
        app.queue.current_index = Some(1);
        app.audio.shared_state.lock().unwrap().shuffle = true;
        app.queue_selected_index = 0;
        app.handle_key(KeyEvent::new(KeyCode::Insert, KeyModifiers::NONE));
        assert_eq!(app.queue_copy_paths(), vec![paths[2].clone()]);
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
        assert_eq!(app.queue_selected_paths.len(), 2);
        app.handle_key(KeyEvent::new(KeyCode::Insert, KeyModifiers::NONE));
        assert_eq!(app.queue_selected_paths.len(), 1);
        app.search.active = true;
        app.search.query = "a.mp3".into();
        app.queue_selected_index = 0;
        app.handle_key(KeyEvent::new(KeyCode::Char('*'), KeyModifiers::NONE));
        assert_eq!(app.queue_selected_paths.len(), 2);
        app.handle_key(KeyEvent::new(KeyCode::Char('*'), KeyModifiers::NONE));
        assert_eq!(app.queue_copy_paths(), vec![paths[2].clone()]);
        app.browser.selected_paths.insert(paths[1].clone());
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::CopyPath);
        let destination = root.path().join("copied");
        app.dest_browser.as_mut().unwrap().current_dir = destination.clone();
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let finished = app.file_progress.lock().unwrap().as_ref().is_some_and(|progress| progress.finished);
            if finished { break; }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(std::fs::read(destination.join("c.mp3")).unwrap(), b"audio-2");
        assert!(!destination.join("b.mp3").exists());
        assert_eq!(app.queue.current_index, Some(1));
        assert!(commands.try_recv().is_err());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.queue_selected_paths.is_empty());
        assert!(app.browser.selected_paths.contains(&paths[1]));
        assert_eq!(app.queue_copy_paths(), vec![paths[0].clone()]);
    }

    #[test]
    fn queue_home_and_end_select_visible_boundaries_without_changing_playback() {
        let root = tempfile::tempdir().unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        let commands = mock_audio(&mut app);
        app.screen = AppScreen::Queue;
        app.queue.clear();
        app.queue.add_many((0..25).map(|i| PathBuf::from(format!("song{i:02}.mp3"))).collect());
        app.queue.current_index = Some(12);
        for shuffle in [false, true] {
            app.queue.shuffle_indices = (0..25).rev().collect();
            app.audio.shared_state.lock().unwrap().shuffle = shuffle;
            for query in ["", "song1", "missing"] {
                app.search.active = !query.is_empty();
                app.search.query = query.into();
                app.queue_selected_index = 0;
                let last = app.queue_items_len().saturating_sub(1);
                app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
                assert_eq!(app.queue_selected_index, last);
                app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
                assert_eq!(app.queue_selected_index, 0);
                assert_eq!(app.queue.current_index, Some(12));
            }
        }
        app.queue.clear();
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.queue_selected_index, 0);
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn queue_page_keys_navigate_filtered_shuffle_and_shift_scrolls_lyrics() {
        let root = tempfile::tempdir().unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        let commands = mock_audio(&mut app);
        app.screen = AppScreen::Queue;
        app.queue.clear();
        app.queue.add_many((0..25).map(|i| PathBuf::from(format!("song{i:02}.mp3"))).collect());
        app.queue.shuffle_indices = (0..25).rev().collect();
        app.queue.current_index = Some(24);
        app.audio.shared_state.lock().unwrap().shuffle = true;
        app.queue_selected_index = 0;
        for expected in [10, 20, 24] {
            app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
            assert_eq!(app.queue_selected_index, expected);
        }
        for expected in [14, 4, 0, 0] {
            app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
            assert_eq!(app.queue_selected_index, expected);
        }
        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::SHIFT));
        assert_eq!(app.lyrics_scroll_offset, 10);
        assert_eq!(app.queue_selected_index, 0);
        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT));
        assert_eq!(app.lyrics_scroll_offset, 0);
        app.search.active = true;
        app.search.query = "song1".into();
        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.queue_selected_index, 9);
        app.search.query = "missing".into();
        app.queue_selected_index = 0;
        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.queue_selected_index, 0);
        assert_eq!(app.queue.current_index, Some(24));
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn enter_on_folder_plays_nested_music_and_arrows_only_navigate() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Album");
        std::fs::create_dir_all(folder.join("Disc 2")).unwrap();
        std::fs::create_dir_all(folder.join(".hidden")).unwrap();
        for name in ["a.mp3", "Disc 2/b.flac", "notes.txt", ".hidden/skip.mp3"] {
            std::fs::write(folder.join(name), []).unwrap();
        }
        for shuffle in [false, true] {
            let (tx, _rx) = channel();
            let mut app = App::new(tx, Some(root.path().into()), None);
            let rx = mock_audio(&mut app);
            app.screen = AppScreen::Browser;
            app.search.active = false;
            app.browser.focused_pane = PaneType::Files;
            app.browser.file_index = app.browser.files.iter().position(|item| item.path == folder).unwrap();
            app.audio.shared_state.lock().unwrap().shuffle = shuffle;
            app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
            assert!(app.browser.expanded_paths.contains(&folder));
            assert!(rx.try_recv().is_err());
            app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
            assert!(!app.browser.expanded_paths.contains(&folder));
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert_eq!(app.queue.items, vec![folder.join("Disc 2/b.flac"), folder.join("a.mp3")]);
            assert_eq!(app.browser.current_dir, root.path());
            assert!(!app.browser.expanded_paths.contains(&folder));
            let first = if shuffle { app.queue.shuffle_indices[0] } else { 0 };
            assert_eq!(app.queue.current_index, Some(first));
            assert!(matches!(rx.try_recv(), Ok(crate::audio::AudioCommand::Play(path)) if path == app.queue.items[first]));
            let previous_queue = app.queue.items.clone();
            app.play_folder(&folder.join(".hidden/nonexistent"));
            assert_eq!(app.queue.items, previous_queue);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn quitting_stops_playback_with_q_and_ctrl_c() {
        let root = tempfile::tempdir().unwrap();
        for key in [KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                    KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)] {
            let (tx, _rx) = channel();
            let mut app = App::new(tx, Some(root.path().into()), None);
            let rx = mock_audio(&mut app);
            app.handle_event(Event::Key(key));
            assert!(app.should_quit);
            assert!(matches!(rx.try_recv(), Ok(crate::audio::AudioCommand::Stop)));
        }
    }

    #[test]
    fn explicit_media_play_and_pause_are_idempotent() {
        let root = tempfile::tempdir().unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        let rx = mock_audio(&mut app);
        app.audio.shared_state.lock().unwrap().status = PlaybackStatus::Paused;
        app.handle_event(Event::MediaPause);
        assert!(rx.try_recv().is_err());
        app.audio.shared_state.lock().unwrap().status = PlaybackStatus::Playing;
        app.handle_event(Event::MediaPlay);
        assert!(rx.try_recv().is_err());
        app.handle_event(Event::MediaPause);
        assert!(matches!(rx.try_recv().unwrap(), crate::audio::AudioCommand::Pause));
    }

    #[test]
    fn tabs_follow_the_registry_and_text_entry_keeps_number_keys() {
        let root = tempfile::tempdir().unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        app.config.music_folders.clear();
        app.podcasts = crate::podcasts::PodcastState::at(root.path().join("Podcasts"));
        for (number, _, screen) in AppScreen::TABS {
            app.handle_key(KeyEvent::new(KeyCode::Char(number), KeyModifiers::NONE));
            assert_eq!(app.screen, screen, "tab {number}");
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE));
        assert_eq!(app.screen, AppScreen::Podcasts);
        assert_eq!(app.podcasts.input, "5");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('6'), KeyModifiers::NONE));
        assert_eq!(app.screen, AppScreen::Radio);
        assert_eq!(app.search.query, "6");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.update = Arc::new(Mutex::new(crate::updater::UpdateProgress::Idle));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 45)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let tabs: String = terminal.backend().buffer().content.iter().skip(43 * 160).take(160).map(|c| c.symbol()).collect();
        assert!(tabs.contains("Radio"));
        for name in ["Browser", "Player", "Podcasts", "Library", "Healer"] { assert!(!tabs.contains(name)); }
        let positions: Vec<_> = ['1', '2', '3', '4', '5', '6'].iter().map(|number| tabs.find(*number).unwrap()).collect();
        assert!(positions.windows(2).all(|p| p[0] < p[1]));
    }

    #[test]
    fn shared_media_shortcuts_pause_stop_seek_and_step_the_correct_source() {
        use crate::audio::AudioCommand;
        let root = tempfile::tempdir().unwrap(); let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        app.podcasts = crate::podcasts::PodcastState::at(root.path().join("Podcasts"));
        let rx = mock_audio(&mut app);
        for screen in [AppScreen::Queue, AppScreen::Radio, AppScreen::Podcasts] {
            app.screen = screen;
            for c in [' ', 'p', 'P'] {
                app.audio.shared_state.lock().unwrap().status = PlaybackStatus::Playing;
                app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
                assert!(matches!(rx.try_recv().unwrap(), AudioCommand::Pause));
                app.audio.shared_state.lock().unwrap().status = PlaybackStatus::Paused;
                app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
                assert!(matches!(rx.try_recv().unwrap(), AudioCommand::Resume));
            }
            app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
            assert!(matches!(rx.try_recv().unwrap(), AudioCommand::Stop));
            assert!(app.podcasts.subscriptions.is_empty(), "Stop must not subscribe");
            app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
            assert!(rx.try_recv().is_err(), "Ctrl+S is not the shared Stop shortcut");
            { let mut state = app.audio.shared_state.lock().unwrap(); state.elapsed_secs = 10; state.duration_secs = 100; }
            app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
            assert!(matches!(rx.try_recv().unwrap(), AudioCommand::Seek(d) if d.as_secs() == 15));
        }
        app.screen = AppScreen::Queue;
        app.queue.items = vec!["a.mp3".into(), "b.mp3".into()]; app.queue.current_index = Some(0);
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(matches!(rx.try_recv().unwrap(), AudioCommand::Play(path) if path == Path::new("b.mp3")));
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        assert!(matches!(rx.try_recv().unwrap(), AudioCommand::Play(path) if path == Path::new("a.mp3")));
        app.screen = AppScreen::Radio; app.radio_selected_index = 0;
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(matches!(rx.try_recv().unwrap(), AudioCommand::PlayStream(station) if station == STATIONS[1]));
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        assert!(matches!(rx.try_recv().unwrap(), AudioCommand::PlayStream(station) if station == STATIONS[0]));
    }

    #[test]
    fn duplicate_selection_and_removal_target_survive_background_scans() {
        let root = tempfile::tempdir().unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        app.screen = AppScreen::Library;
        app.collections = Collections::default();
        app.library.focused_panel = LibraryPanel::Tracks;
        app.library.playlist_index = LibraryState::playlist_names(&app.collections).len() - 1;
        let track = |name: &str, title: &str| LibraryTrack {
            path: root.path().join(name),
            title: Some(title.to_owned()),
            artist: None,
            album: None,
            track: None,
            year: None,
            genre: None,
            duration_secs: Some(120),
        };
        let make_tracks = || vec![
            track("a-1.mp3", "A"), track("a-2.mp3", "A"),
            track("b-1.mp3", "B"), track("b-2.mp3", "B"),
            track("c-1.mp3", "C"), track("c-2.mp3", "C"),
        ];
        let run_scan = |app: &mut App, tracks| {
            app.library.scan_state = ScanState::Scanning;
            app.library.pending_scan = Some(Arc::new(Mutex::new(Some(tracks))));
            app.poll_library_scan();
        };
        app.library.tracks = make_tracks();
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }

        let mut tracks = make_tracks();
        tracks.extend([track("0-1.mp3", "0"), track("0-2.mp3", "0")]);
        run_scan(&mut app, tracks);
        let target = root.path().join("b-1.mp3");
        assert_eq!(app.library.track_index, 4);
        app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(app.pending_library_removal.as_deref(), Some(target.as_path()));

        let mut tracks = make_tracks();
        tracks.retain(|track| track.path != target);
        run_scan(&mut app, tracks);
        assert_eq!(app.pending_library_removal.as_deref(), Some(target.as_path()));
        let visible = app.library.visible_tracks(&app.collections, "", &app.stats);
        assert_eq!(visible[app.library.track_index].path, root.path().join("c-1.mp3"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.pending_library_removal.is_none());
    }

    #[test]
    fn player_update_status_has_its_own_row_with_default_background() {
        use ratatui::{Terminal, backend::TestBackend, style::Color};
        let root = tempfile::tempdir().unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        app.screen = AppScreen::Queue;
        app.update = Arc::new(Mutex::new(crate::updater::UpdateProgress::Error("GitHub status code 403".into())));

        let mut terminal = Terminal::new(TestBackend::new(120, 25)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| (0..120).map(|x| buffer.get(x, y).symbol()).collect::<String>();
        assert!(row(23).contains("Space/p"));
        assert!(row(24).contains("Update failed (U to retry): GitHub status code 403"));
        assert!((0..120).all(|x| buffer.get(x, 24).bg == Color::Reset));
    }

    #[test]
    fn fullscreen_visualizer_uses_the_window_and_keeps_the_player_queue() {
        use ratatui::{Terminal, backend::TestBackend};
        let root = tempfile::tempdir().unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(tx, Some(root.path().into()), None);
        app.screen = AppScreen::Queue;
        app.queue.items = vec!["first.mp3".into(), "second.mp3".into()];
        app.queue_selected_index = 1;
        app.audio.shared_state.lock().unwrap().visualizer_data.fill(1.0);

        let toggle = KeyEvent::new(KeyCode::Char('V'), KeyModifiers::SHIFT);
        app.handle_key(toggle);
        assert_eq!(app.input_mode, InputMode::FullscreenVisualizer);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        app.config.visualizer_mode = VisualizerMode::Spectrum;
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer.get(0, 29).symbol(), "█");
        assert_eq!(buffer.get(99, 29).symbol(), "█");
        assert!(buffer.content.iter().all(|cell| cell.symbol() == "█" || cell.symbol() == " "));

        for mode in [VisualizerMode::Mirror, VisualizerMode::Waveform, VisualizerMode::SignalLevels] {
            app.config.visualizer_mode = mode;
            terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        }

        app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(app.queue.items.len(), 2);
        assert_eq!(app.queue_selected_index, 1);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(app.screen, AppScreen::Queue);
        app.handle_key(toggle);
        app.handle_key(toggle);
        assert_eq!(app.input_mode, InputMode::Normal);
    }

    #[test]
    #[ignore = "manual large-list rendering benchmark"]
    fn performance_render_probe() {
        let (tx, _rx) = channel();
        let root = tempfile::tempdir().unwrap();
        let mut app = App::new(tx, Some(root.path().to_path_buf()), None);
        app.queue.items = (0..10_000).map(|i| PathBuf::from(format!("/music/Artist {}/Album {}/Track {i:05}.mp3", i % 100, i % 300))).collect();
        app.queue_selected_index = 5000;
        app.browser.files = app.queue.items.iter().map(|path| crate::models::FileItem {
            path: path.clone(), name: path.file_name().unwrap().to_string_lossy().into_owned(),
            size: 5_000_000, is_dir: false, modified: None, is_selected: false, metadata: None, depth: 0, is_expanded: false,
        }).collect();
        app.browser.file_index = 5000;
        app.library.tracks = app.queue.items.iter().enumerate().map(|(i, path)| LibraryTrack {
            path: path.clone(), title: Some(format!("Track {i:05}")), artist: Some(format!("Artist {}", i % 100)),
            album: Some(format!("Album {}", i % 300)), track: Some(i as u32 % 12), year: Some(2000 + i as u32 % 25),
            genre: None, duration_secs: Some(240),
        }).collect();
        app.library.sort = crate::library::LibrarySort::Artist;
        app.library.scan_state = ScanState::Done;
        app.library.track_index = 5000;
        app.podcasts = crate::podcasts::PodcastState::at(root.path().join("Podcasts"));
        let show = crate::podcasts::Show { title: "Benchmark podcast".into(), author: "Publisher".into(), url: "https://example.com/feed".into() };
        app.podcasts.feed = Some(crate::podcasts::Feed { show, description: "Description".into(), episodes: (0..2000).map(|i| crate::podcasts::Episode {
            title: format!("Podcast episode {i:04}"), url: format!("https://example.com/{i}.mp3"), date: "".into(), description: "Episode description".repeat(20), mime: "audio/mpeg".into(), duration: "30:00".into(),
        }).collect() });
        app.podcasts.episode_index = 1000;
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 45)).unwrap();
        for (name, screen) in [("browser-10000", AppScreen::Browser), ("queue-10000", AppScreen::Queue),
            ("library-10000-artist", AppScreen::Library), ("podcasts-2000", AppScreen::Podcasts)] {
            app.screen = screen;
            terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let start = std::time::Instant::now();
            for _ in 0..30 { terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap(); }
            eprintln!("{name}: {:.3} ms/frame", start.elapsed().as_secs_f64() * 1000.0 / 30.0);
        }
    }

    #[test]
    fn podcasts_tab_routes_input_and_renders_in_small_and_large_windows() {
        let (tx, _rx) = channel();
        let root = tempfile::tempdir().unwrap();
        let mut app = App::new(tx, Some(root.path().to_path_buf()), None);
        app.podcasts = crate::podcasts::PodcastState::at(root.path().join("Podcasts"));
        app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
        assert_eq!(app.screen, AppScreen::Podcasts);
        assert!(app.podcasts.root.is_dir());
        assert!(app.shows_player());
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(!app.should_quit, "Typing into the feed prompt must not quit");
        assert_eq!(app.podcasts.input, "q");
        app.handle_paste("https://example.com/rss".into());
        assert!(app.podcasts.input.ends_with("https://example.com/rss"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.podcasts.subscriptions.push(crate::podcasts::Show { title: "Subscribed Example".into(),
            author: "Publisher".into(), url: "https://example.com/feed".into() });
        app.podcasts.shows.push(crate::podcasts::Show { title: "Search Example".into(),
            author: "Publisher".into(), url: "https://example.com/search".into() });
        app.podcasts.results_query = "Science podcasts".to_owned();
        for (width, height) in [(45, 12), (160, 45)] {
            let backend = ratatui::backend::TestBackend::new(width, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| crate::ui::render(frame, &mut app)).unwrap();
            let text: String = terminal.backend().buffer().content.iter().map(|c| c.symbol()).collect();
            assert!(text.contains("Podcast"));
            assert!(!text.contains("Visualizer"));
            if width >= 100 {
                assert!(text.contains("Subscriptions"));
                assert!(text.contains("Subscribed Example"));
                assert!(text.contains("Science podcasts"));
                assert!(text.contains("Search Example"));
            }

            app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
            app.handle_paste("Astronomy".into());
            terminal.draw(|frame| crate::ui::render(frame, &mut app)).unwrap();
            let buffer = terminal.backend().buffer();
            let discovery_line: String = (0..width).map(|x| buffer.get(x, 1).symbol()).collect();
            let expected = if width >= 100 { " / Astronomy" } else { " / stronomy" };
            assert!(discovery_line.contains(expected), "{discovery_line}");
            if width >= 100 {
                let result_line: String = (0..width).map(|x| buffer.get(x, 2).symbol()).collect();
                assert!(result_line.contains("Search Example"), "{result_line}");
            }
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert_eq!(app.podcasts.results_query, "Science podcasts");
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        assert_eq!(app.screen, AppScreen::Radio);
    }

    #[test]
    fn test_queue_search_filtering() {
        let (tx, _rx) = channel();
        let mut app = App::new(tx, None, None);

        app.queue.clear();
        app.queue.add(PathBuf::from("dance_electronic.mp3"));
        app.queue.add(PathBuf::from("ambient_chill.wav"));
        app.queue.add(PathBuf::from("rock_classic.flac"));

        let indices = app.get_filtered_queue_indices();
        assert_eq!(indices.len(), 3);
        assert_eq!(indices[0], (0, 0));
        assert_eq!(indices[1], (1, 1));
        assert_eq!(indices[2], (2, 2));

        app.search.active = true;
        app.search.query = "classic".to_string();

        let indices = app.get_filtered_queue_indices();
        assert_eq!(indices.len(), 1);
        assert_eq!(indices[0].0, 2);
        assert_eq!(indices[0].1, 2);
        assert_eq!(app.queue_items_len(), 1);

        app.search.query = "CHILL".to_string();
        let indices = app.get_filtered_queue_indices();
        assert_eq!(indices.len(), 1);
        assert_eq!(indices[0].0, 1);
        assert_eq!(indices[0].1, 1);
        assert_eq!(app.queue_items_len(), 1);

        app.search.query = "pop".to_string();
        assert_eq!(app.queue_items_len(), 0);

        app.search.query = "electronic".to_string();
        app.queue.shuffle_indices = vec![2, 0, 1];
        {
            let mut state = app.audio.shared_state.lock().unwrap();
            state.shuffle = true;
        }

        let indices = app.get_filtered_queue_indices();
        assert_eq!(indices.len(), 1);
        assert_eq!(indices[0], (1, 0));
    }

    #[test]
    fn opening_a_file_queues_its_folder_and_plays_it() {
        let (tx, _rx) = channel();
        let test_root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test_stash_open file");
        let _ = std::fs::remove_dir_all(&test_root);
        std::fs::create_dir_all(&test_root).unwrap();
        for name in ["100.mp3", "10.mp3", "1.mp3", "2.mp3", "12.mp3", "notes.txt"] {
            std::fs::File::create(test_root.join(name)).unwrap();
        }
        let target = test_root.join("2.mp3");

        let uri = format!("file://{}", target.to_string_lossy().replace(' ', "%20"));
        assert_eq!(startup_path(&uri), target);

        let app = App::new(tx, Some(target.clone()), None);
        assert_eq!(app.browser.current_dir, test_root);
        assert_eq!(app.queue.items.len(), 5);
        let names: Vec<_> = app.queue.items.iter().map(|path| path.file_name().unwrap().to_string_lossy()).collect();
        assert_eq!(names, ["1.mp3", "2.mp3", "10.mp3", "12.mp3", "100.mp3"]);
        assert_eq!(app.queue.current_track(), Some(target));

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn test_rename() {
        let (tx, _rx) = channel();
        let test_root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test_stash_rename");

        if test_root.exists() {
            let _ = std::fs::remove_dir_all(&test_root);
        }
        std::fs::create_dir_all(&test_root).unwrap();

        let file_path = test_root.join("test_file.mp3");
        std::fs::File::create(&file_path).unwrap();

        let mut app = App::new(tx, Some(test_root.clone()), None);

        app.browser.focused_pane = PaneType::Files;
        app.browser.file_index = 0;

        app.handle_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));

        assert_eq!(app.input_mode, InputMode::Rename);
        assert_eq!(app.input_value, "test_file.mp3");
        assert_eq!(app.rename_target, Some(file_path.clone()));

        app.input_value = "renamed_file.mp3".to_string();

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.input_value.is_empty());
        assert_eq!(app.rename_target, None);

        assert!(!file_path.exists());
        let new_file_path = test_root.join("renamed_file.mp3");
        assert!(new_file_path.exists());

        assert_eq!(app.browser.files.len(), 1);
        assert_eq!(app.browser.files[0].name, "renamed_file.mp3");

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn artwork_url_escapes_special_characters_and_round_trips() {
        let root = std::env::current_dir().unwrap().join("target/artwork url # test");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("cover%.jpg");
        std::fs::write(&path, []).unwrap();
        let encoded = App::file_url(&path).unwrap();
        assert!(encoded.contains("artwork%20url%20%23%20test/cover%25.jpg"));
        assert_eq!(url::Url::parse(&encoded).unwrap().to_file_path().unwrap(), path);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_find_cover_art() {
        let test_root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test_stash_find_cover_art");

        if test_root.exists() {
            let _ = std::fs::remove_dir_all(&test_root);
        }
        std::fs::create_dir_all(&test_root).unwrap();

        let track_path = test_root.join("song.mp3");
        std::fs::File::create(&track_path).unwrap();

        let cover_path = test_root.join("cover.jpg");
        std::fs::File::create(&cover_path).unwrap();

        let res = App::find_cover_art(&track_path);
        assert!(res.is_some());
        let expected_url = cover_path;
        assert_eq!(res.unwrap(), expected_url);

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn test_image_preview_navigation() {
        let (tx, _rx) = channel();
        let test_root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test_stash_image_preview");

        if test_root.exists() {
            let _ = std::fs::remove_dir_all(&test_root);
        }
        std::fs::create_dir_all(&test_root).unwrap();

        let image_path = test_root.join("test_image.png");
        std::fs::File::create(&image_path).unwrap();

        let mut app = App::new(tx, Some(test_root.clone()), None);

        assert_eq!(app.browser.files.len(), 1);
        assert_eq!(app.browser.files[0].name, "test_image.png");

        app.browser.focused_pane = PaneType::Files;
        app.browser.file_index = 0;

        assert!(matches_image_extension(&image_path));

        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.browser.focused_pane, PaneType::Preview);

        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(app.browser.focused_pane, PaneType::Files);

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn test_text_preview_navigation() {
        let (tx, _rx) = channel();
        let test_root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test_stash_text_preview");

        if test_root.exists() {
            let _ = std::fs::remove_dir_all(&test_root);
        }
        std::fs::create_dir_all(&test_root).unwrap();

        let text_path = test_root.join("test_code.rs");
        std::fs::write(&text_path, "fn main() {\n    println!(\"Hello\");\n}\n// Line 4\n// Line 5\n// Line 6\n// Line 7\n// Line 8\n// Line 9\n// Line 10\n// Line 11\n// Line 12\n").unwrap();

        let mut app = App::new(tx, Some(test_root.clone()), None);

        assert_eq!(app.browser.files.len(), 1);
        assert_eq!(app.browser.files[0].name, "test_code.rs");

        app.browser.focused_pane = PaneType::Files;
        app.browser.file_index = 0;

        assert!(matches_text_extension(&text_path));
        assert!(matches_text_extension(std::path::Path::new("app.desktop")));

        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.browser.focused_pane, PaneType::Preview);

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.text_scroll_offset, 1);

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.text_scroll_offset, 2);

        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.text_scroll_offset, 1);

        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(app.text_scroll_offset, 0);

        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.text_scroll_offset, 10);

        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.text_scroll_offset, 0);

        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(app.browser.focused_pane, PaneType::Files);

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn test_folder_operations() {
        let (tx, _rx) = channel();
        let test_root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test_stash_autocomplete");

        if test_root.exists() {
            let _ = std::fs::remove_dir_all(&test_root);
        }
        std::fs::create_dir_all(&test_root).unwrap();

        let src_dir = test_root.join("src_folder");
        let dest_dir = test_root.join("dest_folder");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("file.txt"), "hello").unwrap();

        let mut app = App::new(tx, Some(test_root.clone()), None);
        app.browser.selected_paths.insert(src_dir.clone());

        app.start_file_operation(dest_dir.clone(), false);

        std::thread::sleep(std::time::Duration::from_millis(100));

        let copied_folder = dest_dir.join("src_folder");
        assert!(copied_folder.exists());
        assert!(copied_folder.join("file.txt").exists());

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn test_copy_move_last_operation_dest() {
        let (tx, _rx) = channel();
        let test_root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test_stash_last_dest");

        if test_root.exists() {
            let _ = std::fs::remove_dir_all(&test_root);
        }
        std::fs::create_dir_all(&test_root).unwrap();

        let file_path = test_root.join("some_file.txt");
        std::fs::write(&file_path, "hello").unwrap();

        let mut app = App::new(tx, Some(test_root.clone()), None);
        app.browser.focused_pane = PaneType::Files;
        app.browser.file_index = 0;

        app.browser.selected_paths.insert(file_path.clone());

        assert_eq!(app.last_operation_dest, "");

        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::CopyPath);
        assert!(app.dest_browser.is_some());

        let dest_v = test_root.join("dest_v");
        app.dest_browser.as_mut().unwrap().current_dir = dest_v.clone();

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));

        assert_eq!(app.last_operation_dest, dest_v.to_string_lossy());

        std::thread::sleep(std::time::Duration::from_millis(100));

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        app.browser.selected_paths.insert(file_path.clone());
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::MovePath);

        assert_eq!(
            app.dest_browser.as_ref().unwrap().current_dir,
            PathBuf::from(&app.last_operation_dest)
        );

        let dest_y = test_root.join("dest_y");
        app.dest_browser.as_mut().unwrap().current_dir = dest_y.clone();
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));

        assert_eq!(app.last_operation_dest, dest_y.to_string_lossy());

        let _ = std::fs::remove_dir_all(&test_root);
    }
}
