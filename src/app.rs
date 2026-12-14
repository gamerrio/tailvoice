//! Tauri desktop backend.
//!
//! The UI lives in `ui/` (plain HTML/CSS/JS, no bundler required). This module
//! owns the long-lived application state and multiplexes it through a small
//! command surface plus a periodic snapshot event.

use crate::audio::{
    list_input_devices, list_output_devices, AudioEngine, AudioSettings, AudioShared,
};
use crate::chat_store::{ChatBody, ChatEntry, ChatStore};
use crate::config::{
    make_badge, AppConfig, AppPaths, HotkeyAction, HotkeyBinding, OverlayCorner, PeerGroup,
    SavedPeer, ThemeChoice,
};
use crate::ipc::{AppCommand, HotkeyController, HotkeyRuntimeStatus};
use crate::media::{MediaLibrary, SoundEntry, StickerEntry};
use crate::music::YtSearchResult;
use crate::net::{
    AutoSync, NetCommand, NetworkHandle, PeerInfo, ReceivedChatEvent, ReceivedMediaEvent,
    ReceivedMusicEvent, ReceivedScreenFrame, ReceivedStickerEvent,
};
use crate::screen::{
    list_capture_sources, new_frame_store, spawn_screen_decoder, start_screen_capture,
    store_remove, CaptureSourceInfo, FrameStore, ScreenCaptureSettings, ScreenSession,
};
use crate::overlay::{start_overlay_backend, OverlaySettings, OverlayShared};
use crate::protocol::{
    FileKind, MUSIC_LOAD, MUSIC_PAUSE, MUSIC_PLAY, MUSIC_SEEK, MUSIC_STOP,
};
use crossbeam_channel::{Receiver, Sender};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};

pub const TICK_MS: u64 = 120;
pub const STATE_EVENT: &str = "tailvoice-state";
/// Set when the user explicitly quits (tray menu / quit button), as opposed
/// to closing the window, which hides to the tray by default.
pub static FORCE_QUIT: AtomicBool = AtomicBool::new(false);
/// Whether a tray icon was successfully created (close-to-tray needs it).
pub static TRAY_OK: AtomicBool = AtomicBool::new(false);
const SYSTEM_DEFAULT: &str = "System default";
const TOAST_TTL: Duration = Duration::from_secs(4);
const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(600);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Screen-share quality presets: (max width, fps, bitrate kbps). The height
/// follows from the source aspect ratio, so 1280 is "720p" for 16:9 content.
fn screen_preset(name: &str) -> Option<(u32, u32, u32)> {
    match name {
        "480p30" => Some((854, 30, 1_200)),
        "720p30" => Some((1280, 30, 2_500)),
        "720p60" => Some((1280, 60, 4_000)),
        "1080p30" => Some((1920, 30, 4_500)),
        "1080p60" => Some((1920, 60, 7_000)),
        "1440p60" => Some((2560, 60, 12_000)),
        _ => None,
    }
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn hex_hash(hash: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in hash {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn theme_from_str(value: &str) -> Option<ThemeChoice> {
    ThemeChoice::ALL
        .iter()
        .copied()
        .find(|t| format!("{t:?}") == value || t.label() == value)
}

fn corner_from_str(value: &str) -> Option<OverlayCorner> {
    OverlayCorner::ALL
        .iter()
        .copied()
        .find(|c| format!("{c:?}") == value || c.label() == value)
}

fn file_kind_from_str(value: &str) -> Option<FileKind> {
    match value.to_ascii_lowercase().as_str() {
        "sound" | "audio" => Some(FileKind::Sound),
        "sticker" | "image" => Some(FileKind::Sticker),
        "media" | "chatmedia" | "chat_media" | "file" => Some(FileKind::ChatMedia),
        _ => None,
    }
}

fn ext_of(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or("bin")
        .to_ascii_lowercase()
}

/// Formats symphonia can decode and the group-music player can sync. When a
/// hosted file is audio we play it as a track; anything else is shared as a
/// normal chat attachment.
fn is_supported_music_file(path: &Path) -> bool {
    matches!(
        ext_of(path).as_str(),
        "mp3" | "m4a" | "mp4" | "aac" | "opus" | "ogg" | "oga" | "flac" | "wav" | "webm"
    )
}

fn hash_file(path: &Path) -> std::io::Result<[u8; 32]> {
    use std::io::Read;
    let mut hasher = blake3::Hasher::new();
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Track ids for hosted local files: deterministic from the content hash so
/// every peer computes the same id after downloading the same bytes.
fn music_file_id(hash: &[u8; 32]) -> String {
    format!("file:{}", hex_hash(hash))
}

#[derive(Clone, Debug)]
enum UiEvent {
    Picked { kind: FileKind, path: PathBuf },
    /// A file picked from the Music tab's "Host file" button. Audio files are
    /// shared *and* played as a synced group track; anything else is shared
    /// through chat so the squad can download it.
    PickedHost { path: PathBuf },
    Notice { message: String },
    HostPicked { path: PathBuf, is_dir: bool },
}

enum AudioCtl {
    Restart {
        input: Option<String>,
        output: Option<String>,
        reply: Sender<AudioRuntimeStatus>,
    },
    Shutdown,
}

enum HotkeyCtl {
    Update {
        bindings: Vec<HotkeyBinding>,
        ptt_key: String,
    },
}

#[derive(Clone, Default, Serialize)]
pub struct AudioRuntimeStatus {
    pub backend: String,
    pub input_error: Option<String>,
    pub output_error: Option<String>,
}

fn read_audio_status(engine: &AudioEngine) -> AudioRuntimeStatus {
    AudioRuntimeStatus {
        backend: engine.backend_name.to_string(),
        input_error: engine.input_error.clone(),
        output_error: engine.output_error.clone(),
    }
}

#[derive(Clone)]
struct MusicTrackMeta {
    video_id: String,
    title: String,
    duration_ms: u64,
}

struct MusicProgressEvent {
    video_id: String,
    fraction: f32,
}

struct MusicDownloadDone {
    video_id: String,
    title: String,
    duration_ms: u64,
    result: Result<PathBuf, String>,
    /// A queued track fetched ahead of time; never interrupt the current one.
    prefetch: bool,
}

/// One entry in the local play queue ("up next"). Queues are not broadcast:
/// whoever starts a track drives playback, and their queue decides what comes
/// after it on every listener.
#[derive(Clone)]
struct MusicQueueItem {
    video_id: String,
    title: String,
    duration_ms: u64,
}

pub struct AppCore {
    paths: AppPaths,
    config: AppConfig,
    audio: Arc<AudioShared>,
    audio_ctl: Sender<AudioCtl>,
    audio_status: Arc<Mutex<AudioRuntimeStatus>>,
    net: NetworkHandle,
    media: Arc<MediaLibrary>,
    overlay: Arc<OverlayShared>,
    auto_sync: Arc<AutoSync>,
    hotkey_ctl: Sender<HotkeyCtl>,
    hotkey_status: Arc<Mutex<Option<Arc<Mutex<HotkeyRuntimeStatus>>>>>,
    cmd_rx: Receiver<AppCommand>,
    sticker_rx: Receiver<ReceivedStickerEvent>,
    chat_rx: Receiver<ReceivedChatEvent>,
    media_rx: Receiver<ReceivedMediaEvent>,
    ui_tx: Sender<UiEvent>,
    ui_rx: Receiver<UiEvent>,
    chat_store: ChatStore,
    chats: Vec<ChatEntry>,
    next_chat_id: u64,
    chat_revision: u64,
    peer_mutes: HashMap<SocketAddr, bool>,
    peer_volumes: HashMap<SocketAddr, f32>,
    sounds: Vec<SoundEntry>,
    stickers: Vec<StickerEntry>,
    input_devices: Vec<String>,
    output_devices: Vec<String>,
    toast: Option<(String, Instant)>,
    quick_bar_open: bool,
    config_dirty: bool,
    last_config_save: Instant,
    // Screen sharing + group music.
    audio_net_tx: Sender<crate::audio::OutboundAudio>,
    frame_store: FrameStore,
    screen_session: Option<ScreenSession>,
    screen_sharing: bool,
    screen_video: bool,
    screen_audio: bool,
    screen_status_tx: Sender<String>,
    screen_status_rx: Receiver<String>,
    screen_sources: Vec<CaptureSourceInfo>,
    screen_sources_tx: Sender<Vec<CaptureSourceInfo>>,
    screen_sources_rx: Receiver<Vec<CaptureSourceInfo>>,
    screen_sources_pending: bool,
    screen_gen: u64,
    music_rx: Receiver<ReceivedMusicEvent>,
    music_search_tx: Sender<Result<Vec<YtSearchResult>, String>>,
    music_search_rx: Receiver<Result<Vec<YtSearchResult>, String>>,
    music_download_tx: Sender<MusicDownloadDone>,
    music_download_rx: Receiver<MusicDownloadDone>,
    music_progress_tx: Sender<MusicProgressEvent>,
    music_progress_rx: Receiver<MusicProgressEvent>,
    music_download_progress: HashMap<String, f32>,
    music_error: Option<String>,
    /// Files we host for peers to download on request (Files tab).
    hosted_files: Vec<crate::net::HostedFileEntry>,
    music_results: Vec<YtSearchResult>,
    music_searching: bool,
    music_yt_dlp: bool,
    music_track: Option<MusicTrackMeta>,
    music_controller: bool,
    music_seq: u64,
    music_inflight: HashSet<String>,
    music_queue: Vec<MusicQueueItem>,
    /// Local file tracks ("file:<blake3-hex>") already present on this machine.
    music_files: HashMap<String, PathBuf>,
    /// A remote host announced a local-file track whose transfer hasn't
    /// finished yet; load it once the ChatMedia event arrives.
    music_pending_file: Option<MusicQueueItem>,
    music_pending_remote: Option<ReceivedMusicEvent>,
    music_applied: HashMap<SocketAddr, u64>,
    music_last_sync: Instant,
    music_last_advance: Instant,
    window_visible: bool,
}

#[derive(Serialize, Clone)]
pub struct ItemView {
    pub name: String,
    pub path: String,
    pub ext: String,
}

#[derive(Serialize, Clone)]
pub struct PeerView {
    pub addr: String,
    pub name: String,
    pub connected: bool,
    pub rtt_ms: Option<u32>,
    pub last_seen_ms: Option<u64>,
    pub speaking: bool,
    pub soundboarding: bool,
    pub muted: bool,
    pub volume: f32,
    pub screen_sharing: bool,
    pub screen_video: bool,
    pub screen_width: u16,
    pub screen_height: u16,
}

#[derive(Serialize, Clone)]
pub struct RosterView {
    pub name: String,
    pub badge: String,
    pub addr: Option<String>,
    pub connected: bool,
    pub speaking: bool,
    pub muted: bool,
    pub volume: f32,
    pub rtt_ms: Option<u32>,
    pub saved: bool,
}

#[derive(Serialize, Clone)]
pub struct PathsView {
    pub config_dir: String,
    pub chat_dir: String,
    pub music_dir: String,
    pub media_dir: String,
    pub sounds_dir: String,
    pub stickers_dir: String,
    pub cache_dir: String,
}

#[derive(Serialize, Clone)]
pub struct DevicesView {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}

#[derive(Serialize, Clone, Default)]
pub struct HotkeyStatusView {
    pub global_hotkey_active: bool,
    pub evdev_devices_opened: usize,
    pub evdev_permission_denied: bool,
}

#[derive(Serialize, Clone)]
pub struct StatusView {
    pub muted: bool,
    pub deafened: bool,
    pub ptt_held: bool,
    pub transmitting: bool,
    pub mic_level: f32,
    pub toast: Option<String>,
    pub quick_bar_open: bool,
    pub bound_port: u16,
    pub tailscale_ip: Option<String>,
    pub bind_error: Option<String>,
    pub audio: AudioRuntimeStatus,
    pub hotkeys: HotkeyStatusView,
}

#[derive(Serialize, Clone)]
pub struct YtResultView {
    /// Field names must match the frontend (`r.video_id`, `r.duration_ms`);
    /// a mismatch here made every result button send an empty video id and
    /// fail with "invalid video id".
    pub video_id: String,
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
}

#[derive(Serialize, Clone)]
pub struct MusicTrackView {
    pub video_id: String,
    pub title: String,
    pub playing: bool,
    pub loaded: bool,
    pub downloading: bool,
    pub download_progress: Option<f32>,
    pub position_ms: u64,
    pub duration_ms: u64,
}

#[derive(Serialize, Clone)]
pub struct MusicQueueView {
    pub video_id: String,
    pub title: String,
    pub duration_ms: u64,
    /// Local hosted file that is no longer (or not yet) available here.
    pub available: bool,
}

#[derive(Serialize, Clone)]
pub struct MusicView {
    pub track: Option<MusicTrackView>,
    pub results: Vec<YtResultView>,
    pub queue: Vec<MusicQueueView>,
    pub searching: bool,
    pub yt_dlp_available: bool,
    pub error: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct ScreenShareView {
    pub key: String,
    pub name: String,
    pub width: u16,
    pub height: u16,
    pub video: bool,
    pub jpeg: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct ScreenView {
    pub sharing: bool,
    pub video: bool,
    pub audio: bool,
    pub shares: Vec<ScreenShareView>,
    /// Pickable capture sources (monitors + windows) for the picker UI.
    pub sources: Vec<CaptureSourceInfo>,
}

#[derive(Serialize, Clone)]
pub struct HostedView {
    pub name: String,
    pub path: String,
    pub size: u64,
}

#[derive(Serialize, Clone)]
pub struct PeerFilesView {
    pub name: String,
    pub addr: String,
    pub files: Vec<HostedView>,
}

#[derive(Serialize, Clone)]
pub struct FilesView {
    pub mine: Vec<HostedView>,
    pub peers: Vec<PeerFilesView>,
}

#[derive(Serialize, Clone)]
pub struct Snapshot {
    pub config: AppConfig,
    pub active_group: usize,
    pub peers: Vec<PeerView>,
    pub roster: Vec<RosterView>,
    pub sounds: Vec<ItemView>,
    pub stickers: Vec<ItemView>,
    pub devices: DevicesView,
    pub paths: PathsView,
    pub status: StatusView,
    pub chat_revision: u64,
    pub chats: Option<Vec<ChatEntry>>,
    pub music: MusicView,
    pub screen: ScreenView,
    pub files: FilesView,
}

impl AppCore {
    #[allow(clippy::too_many_arguments)]
    fn new(
        paths: AppPaths,
        config: AppConfig,
        audio: Arc<AudioShared>,
        audio_ctl: Sender<AudioCtl>,
        audio_status: Arc<Mutex<AudioRuntimeStatus>>,
        net: NetworkHandle,
        media: Arc<MediaLibrary>,
        overlay: Arc<OverlayShared>,
        auto_sync: Arc<AutoSync>,
        hotkey_ctl: Sender<HotkeyCtl>,
        hotkey_status: Arc<Mutex<Option<Arc<Mutex<HotkeyRuntimeStatus>>>>>,
        cmd_rx: Receiver<AppCommand>,
        sticker_rx: Receiver<ReceivedStickerEvent>,
        chat_rx: Receiver<ReceivedChatEvent>,
        media_rx: Receiver<ReceivedMediaEvent>,
        ui_rx: Receiver<UiEvent>,
        ui_tx: Sender<UiEvent>,
        audio_net_tx: Sender<crate::audio::OutboundAudio>,
        frame_store: FrameStore,
        screen_status_tx: Sender<String>,
        screen_status_rx: Receiver<String>,
        screen_sources_tx: Sender<Vec<CaptureSourceInfo>>,
        screen_sources_rx: Receiver<Vec<CaptureSourceInfo>>,
        music_rx: Receiver<ReceivedMusicEvent>,
        music_search_tx: Sender<Result<Vec<YtSearchResult>, String>>,
        music_search_rx: Receiver<Result<Vec<YtSearchResult>, String>>,
        music_download_tx: Sender<MusicDownloadDone>,
        music_download_rx: Receiver<MusicDownloadDone>,
        music_progress_tx: Sender<MusicProgressEvent>,
        music_progress_rx: Receiver<MusicProgressEvent>,
    ) -> Self {
        let chat_store = ChatStore::new(paths.chat_dir.clone());
        let group_name = config
            .groups
            .get(config.selected_group)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "Main Squad".into());
        let chats = chat_store.load(&group_name);
        let next_chat_id = chats.iter().map(|c| c.id).max().unwrap_or(0) + 1;
        let sounds = media.scan_sounds();
        let stickers = media.scan_stickers();
        let input_devices = list_input_devices();
        let output_devices = list_output_devices();

        Self {
            paths,
            config,
            audio,
            audio_ctl,
            audio_status,
            net,
            media,
            overlay,
            auto_sync,
            hotkey_ctl,
            hotkey_status,
            cmd_rx,
            sticker_rx,
            chat_rx,
            media_rx,
            ui_tx,
            ui_rx,
            chat_store,
            chats,
            next_chat_id,
            chat_revision: 1,
            peer_mutes: HashMap::new(),
            peer_volumes: HashMap::new(),
            sounds,
            stickers,
            input_devices,
            output_devices,
            toast: None,
            quick_bar_open: false,
            config_dirty: false,
            last_config_save: Instant::now(),
            audio_net_tx,
            frame_store,
            screen_session: None,
            screen_sharing: false,
            screen_video: false,
            screen_audio: false,
            screen_status_tx,
            screen_status_rx,
            screen_sources: Vec::new(),
            screen_sources_tx,
            screen_sources_rx,
            screen_sources_pending: false,
            screen_gen: 0,
            music_rx,
            music_search_tx,
            music_search_rx,
            music_download_tx,
            music_download_rx,
            music_progress_tx,
            music_progress_rx,
            music_download_progress: HashMap::new(),
            music_error: None,
            hosted_files: Vec::new(),
            music_results: Vec::new(),
            music_searching: false,
            music_yt_dlp: crate::music::yt_dlp_available(),
            music_track: None,
            music_controller: false,
            music_seq: 0,
            music_inflight: HashSet::new(),
            music_queue: Vec::new(),
            music_files: HashMap::new(),
            music_pending_file: None,
            music_pending_remote: None,
            music_applied: HashMap::new(),
            music_last_sync: Instant::now(),
            music_last_advance: Instant::now(),
            window_visible: true,
        }
    }

    fn active_group_idx(&self) -> usize {
        self.config
            .selected_group
            .min(self.config.groups.len().saturating_sub(1))
    }

    fn active_group_name(&self) -> String {
        self.config
            .groups
            .get(self.active_group_idx())
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "Main Squad".into())
    }

    fn notify(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
    }

    fn mark_dirty(&mut self) {
        self.config_dirty = true;
    }

    fn flush_config(&mut self, force: bool) {
        if !self.config_dirty {
            return;
        }
        if !force && self.last_config_save.elapsed() < CONFIG_SAVE_DEBOUNCE {
            return;
        }
        let _ = self.paths.save_config(&self.config);
        self.config_dirty = false;
        self.last_config_save = Instant::now();
    }

    fn sync_audio_settings(&self) {
        let mut settings = self.audio.settings.lock().unwrap();
        *settings = AudioSettings {
            vad_threshold: self.config.vad_threshold,
            push_to_talk: self.config.push_to_talk,
            mic_gain: self.config.mic_gain,
            master_voice_volume: self.config.master_voice_volume,
            local_soundboard_volume: self.config.local_soundboard_volume,
            remote_soundboard_volume: self.config.remote_soundboard_volume,
            screen_volume: self.config.screen_audio_volume,
            music_volume: self.config.music_volume,
        };
    }

    fn sync_overlay_settings(&self) {
        self.overlay.update_settings(OverlaySettings {
            enabled: self.config.overlay_enabled,
            corner: self.config.overlay_corner,
            size: self.config.overlay_size,
            margin: self.config.overlay_margin,
            duration_ms: self.config.overlay_duration_ms,
        });
    }

    fn restart_audio(&mut self) {
        let reply = crossbeam_channel::bounded(1);
        let _ = self.audio_ctl.send(AudioCtl::Restart {
            input: self.config.input_device.clone(),
            output: self.config.output_device.clone(),
            reply: reply.0,
        });
        if let Ok(status) = reply.1.recv_timeout(Duration::from_secs(4)) {
            *self.audio_status.lock().unwrap() = status;
        }
    }

    fn update_hotkeys(&mut self) {
        let _ = self.hotkey_ctl.send(HotkeyCtl::Update {
            bindings: self.config.hotkeys.clone(),
            ptt_key: self.config.ptt_key.clone(),
        });
        self.mark_dirty();
    }

    fn select_group(&mut self, idx: usize) {
        if idx >= self.config.groups.len() {
            return;
        }
        self.config.selected_group = idx;
        let (name, addrs) = {
            let group = &self.config.groups[idx];
            (
                group.name.clone(),
                group
                    .members
                    .iter()
                    .map(|m| m.addr.clone())
                    .collect::<Vec<_>>(),
            )
        };
        self.chats = self.chat_store.load(&name);
        self.next_chat_id = self.chats.iter().map(|c| c.id).max().unwrap_or(0) + 1;
        self.chat_revision = self.chat_revision.wrapping_add(1);
        if self.config.auto_join_group {
            let _ = self.net.cmd_tx.send(NetCommand::SwitchGroupPeers(addrs));
            self.notify(format!("Joined {name}"));
        } else {
            let _ = self.net.cmd_tx.send(NetCommand::DisconnectAll);
            self.notify(format!("Selected {name} (not connecting)"));
        }
        self.mark_dirty();
    }

    fn append_chat(&mut self, sender: String, is_self: bool, body: ChatBody) {
        let entry = ChatEntry {
            id: self.next_chat_id,
            sender,
            is_self,
            at_ms: now_ms(),
            body,
        };
        self.next_chat_id = self.next_chat_id.wrapping_add(1).max(1);
        self.chats.push(entry.clone());
        if self.chats.len() > 1200 {
            self.chats.remove(0);
        }
        let group_name = self.active_group_name();
        let _ = self.chat_store.append(&group_name, &entry);
        self.chat_revision = self.chat_revision.wrapping_add(1);
    }

    fn send_chat(&mut self, text: String) {
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let _ = self.net.cmd_tx.send(NetCommand::SendChat(text.clone()));
        let name = self.config.display_name.clone();
        self.append_chat(name, true, ChatBody::Text { text });
    }

    fn play_sound_entry(&mut self, entry: &SoundEntry) {
        match self.media.load_sound_pcm(&entry.path) {
            Ok(pcm) => {
                self.audio.play_sound_clip(pcm);
                self.notify(format!("Playing {}", entry.name));
            }
            Err(err) => self.notify(format!("Sound error ({}): {err}", entry.name)),
        }
    }

    fn play_sound_query(&mut self, query: &str) {
        match self.media.find_sound(query) {
            Some(entry) => self.play_sound_entry(&entry),
            None => self.notify(format!("Sound not found: {query}")),
        }
    }

    fn send_sticker_entry(&mut self, entry: &StickerEntry) {
        match self.media.load_sticker(entry) {
            Ok(decoded) => {
                let cache_path = self.media.cache_path_for(&decoded.hash, &decoded.ext);
                let _ = std::fs::write(&cache_path, decoded.wire_bytes.as_slice());
                if self.config.show_own_stickers_in_overlay {
                    self.overlay
                        .push_sticker(self.config.display_name.clone(), decoded.clone());
                }
                let _ = self.net.cmd_tx.send(NetCommand::ShareFile {
                    kind: FileKind::Sticker,
                    name: decoded.label.clone(),
                    ext: decoded.ext.clone(),
                    bytes: decoded.wire_bytes.as_slice().to_vec(),
                });
                let name = self.config.display_name.clone();
                self.append_chat(
                    name,
                    true,
                    ChatBody::Sticker {
                        label: decoded.label.clone(),
                        path: cache_path,
                        hash: hex_hash(&decoded.hash),
                    },
                );
                self.notify(format!("Sent sticker: {}", decoded.label));
            }
            Err(err) => self.notify(format!("Sticker error ({}): {err}", entry.name)),
        }
    }

    fn send_sticker_query(&mut self, query: &str) {
        match self.media.find_sticker(query) {
            Some(entry) => self.send_sticker_entry(&entry),
            None => self.notify(format!("Sticker not found: {query}")),
        }
    }

    fn refresh_media(&mut self) {
        self.sounds = self.media.scan_sounds();
        self.stickers = self.media.scan_stickers();
    }

    fn broadcast_inventory_if_enabled(&self) {
        if self.config.auto_sync_sounds || self.config.auto_sync_stickers {
            let _ = self.net.cmd_tx.send(NetCommand::BroadcastInventory);
        }
    }

    fn handle_app_command(&mut self, cmd: AppCommand) {
        match cmd {
            AppCommand::SendSticker(name) => self.send_sticker_query(&name),
            AppCommand::PlaySound(name) => self.play_sound_query(&name),
            AppCommand::StopSounds => {
                self.audio.stop_all_sounds();
                self.notify("Stopped all soundboard clips");
            }
            AppCommand::ToggleMute => {
                let prev = self.audio.muted.load(Ordering::Relaxed);
                self.audio.muted.store(!prev, Ordering::Relaxed);
            }
            AppCommand::ToggleDeafen => {
                let prev = self.audio.deafened.load(Ordering::Relaxed);
                self.audio.deafened.store(!prev, Ordering::Relaxed);
            }
            AppCommand::ToggleQuickBar => {
                self.quick_bar_open = !self.quick_bar_open;
            }
        }
    }

    /// Drain all cross-thread channels so the UI snapshot is current.
    fn process_events(&mut self) {
        while let Ok(event) = self.sticker_rx.try_recv() {
            self.overlay
                .push_sticker(event.sender_name.clone(), event.sticker.clone());
            self.append_chat(
                event.sender_name,
                false,
                ChatBody::Sticker {
                    label: event.sticker.label.clone(),
                    path: self
                        .media
                        .cache_path_for(&event.sticker.hash, &event.sticker.ext),
                    hash: hex_hash(&event.sticker.hash),
                },
            );
        }

        while let Ok(event) = self.chat_rx.try_recv() {
            // Streamer-chat style overlay bubble (Windows overlay window /
            // Linux Wayland queue). Own messages are not echoed.
            self.overlay
                .push_chat(event.sender_name.clone(), event.text.clone());
            self.append_chat(
                event.sender_name,
                false,
                ChatBody::Text { text: event.text },
            );
        }

        while let Ok(event) = self.media_rx.try_recv() {
            match event.kind {
                FileKind::ChatMedia => {
                    let is_image = FileKind::is_image_name(&event.ext);
                    // A remote DJ announced a hosted track before the transfer
                    // finished. Identify it by content hash and start it now.
                    if let Some(pending) = self.music_pending_file.clone() {
                        if let Ok(hash) = hash_file(&event.path) {
                            let id = music_file_id(&hash);
                            if id == pending.video_id {
                                self.music_files.insert(id.clone(), event.path.clone());
                                self.music_pending_file = None;
                                self.notify(format!(
                                    "Downloaded \"{}\" — starting it for everyone",
                                    pending.title
                                ));
                                self.music_load_local_file(&id, &pending.title, &event.path);
                            }
                        }
                    }
                    self.append_chat(
                        event.sender_name,
                        false,
                        ChatBody::Media {
                            name: format!("{}.{}", event.name, event.ext),
                            path: event.path,
                            size: event.size,
                            is_image,
                        },
                    );
                }
                FileKind::Sticker => {
                    self.notify(format!("Synced sticker: {}", event.name));
                    self.stickers = self.media.scan_stickers();
                }
                FileKind::Sound => {
                    self.notify(format!("Synced sound: {}", event.name));
                    self.sounds = self.media.scan_sounds();
                }
            }
        }

        while let Ok(msg) = self.screen_status_rx.try_recv() {
            if let Some(rest) = msg.strip_prefix("\u{1}screen-ended:") {
                // Capture thread ended unexpectedly (window closed, capture
                // died): clear the session so we and peers stop showing it.
                let (gen_part, note) = match rest.split_once(':') {
                    Some((g, n)) => (g, n.to_string()),
                    None => (rest, String::new()),
                };
                let gen: u64 = gen_part.parse().unwrap_or(0);
                let current = self.screen_session.as_ref().map(|s| s.gen);
                if current == Some(gen) {
                    self.stop_screen_session();
                    if !note.is_empty() {
                        self.notify(note);
                    }
                }
                continue;
            }
            self.notify(msg);
        }

        while let Ok(sources) = self.screen_sources_rx.try_recv() {
            self.screen_sources = sources;
            self.screen_sources_pending = false;
        }

        while let Ok(results) = self.music_search_rx.try_recv() {
            self.music_searching = false;
            match results {
                Ok(list) => self.music_results = list,
                Err(e) => self.notify(format!("YouTube search failed: {e}")),
            }
        }

        while let Ok(ev) = self.music_progress_rx.try_recv() {
            self.music_download_progress.insert(ev.video_id, ev.fraction);
        }
        while let Ok(done) = self.music_download_rx.try_recv() {
            self.handle_music_downloaded(done);
        }

        while let Ok(event) = self.music_rx.try_recv() {
            self.handle_remote_music(event);
        }

        // Keep followers aligned while we are the music controller.
        if self.music_controller && self.music_track.is_some() {
            let snap = self.audio.music_snapshot();
            if snap.playing && self.music_last_sync.elapsed() >= Duration::from_secs(5) {
                self.music_last_sync = Instant::now();
                self.music_broadcast(MUSIC_PLAY, snap.position_ms);
            }
        }
        self.music_maybe_auto_advance();

        while let Ok(event) = self.ui_rx.try_recv() {
            match event {
                UiEvent::Picked { kind, path } => self.handle_picked(kind, path),
                UiEvent::PickedHost { path } => self.host_local_file(path),
                UiEvent::Notice { message } => self.notify(message),
                UiEvent::HostPicked { path, is_dir } => self.host_pick_path(&path, is_dir),
            }
        }

        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.handle_app_command(cmd);
        }

        if let Some((_, shown)) = &self.toast {
            if shown.elapsed() > TOAST_TTL {
                self.toast = None;
            }
        }
    }

    // ----- screen sharing ---------------------------------------------------

    fn stop_screen_session(&mut self) {
        if let Some(mut session) = self.screen_session.take() {
            session.stop();
        }
        self.screen_sharing = false;
        self.screen_video = false;
        self.screen_audio = false;
        store_remove(&self.frame_store, "local");
        let _ = self.net.cmd_tx.send(NetCommand::SetScreenState {
            sharing: false,
            video: false,
            width: 0,
            height: 0,
        });
    }

    // ----- shared group music ----------------------------------------------

    fn music_adjusted_position(&self, ev: &ReceivedMusicEvent) -> u64 {
        if ev.sent_at_ms == 0 {
            return ev.position_ms;
        }
        ev.position_ms
            .saturating_add(now_ms().saturating_sub(ev.sent_at_ms))
    }

    fn music_broadcast(&mut self, action: u8, position_ms: u64) {
        self.music_seq = self.music_seq.wrapping_add(1).max(1);
        let (video_id, title, duration_ms) = match &self.music_track {
            Some(m) => (m.video_id.clone(), m.title.clone(), m.duration_ms),
            None => (String::new(), String::new(), 0),
        };
        let _ = self.net.cmd_tx.send(NetCommand::SendMusicControl {
            seq: self.music_seq,
            action,
            video_id,
            title,
            position_ms,
            duration_ms,
            sent_at_ms: now_ms(),
        });
    }

    fn ensure_music_download(
        &mut self,
        video_id: &str,
        title: &str,
        duration_ms: u64,
        prefetch: bool,
    ) {
        if video_id.starts_with("file:")
            || !crate::music::valid_video_id(video_id)
            || self.music_inflight.contains(video_id)
        {
            return;
        }
        self.music_inflight.insert(video_id.to_string());
        self.music_download_progress.insert(video_id.to_string(), 0.0);
        let dir = self.paths.music_dir.clone();
        let tx = self.music_download_tx.clone();
        let progress_tx = self.music_progress_tx.clone();
        let video_id = video_id.to_string();
        let title = title.to_string();
        std::thread::Builder::new()
            .name("music-download".into())
            .spawn(move || {
                // Adapt the downloader's f32 progress channel into app events.
                let (ptx, prx) = crossbeam_channel::bounded::<f32>(64);
                let fwd_id = video_id.clone();
                let fwd_tx = progress_tx.clone();
                std::thread::spawn(move || {
                    for fraction in prx.iter() {
                        let _ = fwd_tx.send(MusicProgressEvent {
                            video_id: fwd_id.clone(),
                            fraction,
                        });
                    }
                });
                let result = crate::music::download_audio_progress(&dir, &video_id, Some(&ptx));
                let _ = tx.send(MusicDownloadDone {
                    video_id,
                    title,
                    duration_ms,
                    result,
                    prefetch,
                });
            })
            .expect("spawn music-download");
    }

    /// Decode music audio, rescuing codec failures ("Audio codec error")
    /// by transcoding with ffmpeg once and retrying — ffmpeg decodes
    /// containers/codecs symphonia may not (webm/opus, odd muxed MP4s).
    fn load_music_pcm(&self, path: &Path) -> Result<Arc<Vec<f32>>, String> {
        match self.media.load_sound_pcm(path) {
            Ok(pcm) => Ok(pcm),
            Err(first) => {
                let fallback = crate::music::transcode_audio_fallback(path)
                    .map_err(|e| format!("{first} (ffmpeg fallback also failed: {e})"))?;
                self.media
                    .load_sound_pcm(&fallback)
                    .map_err(|e| format!("{first}; transcoded retry also failed: {e}"))
            }
        }
    }

    /// Decode a local audio file (a hosted track) and hand it to the mixer.
    /// The duration comes from the decoded PCM, so peers can show a seek bar
    /// even when the host didn't know the length up front.
    fn music_load_local_file(&mut self, video_id: &str, title: &str, path: &Path) {
        let pcm = match self.load_music_pcm(path) {
            Ok(pcm) => pcm,
            Err(e) => {
                self.notify(format!("Could not play \"{title}\": {e}"));
                return;
            }
        };
        let duration_ms = (pcm.len() as u64 * 1000) / 48_000;
        self.audio.music_stop();
        self.audio.music_load(video_id, title, pcm);
        if let Some(meta) = self.music_track.as_mut() {
            if meta.video_id == video_id && meta.duration_ms == 0 {
                meta.duration_ms = duration_ms;
            }
        }
        let still_current = self
            .music_track
            .as_ref()
            .map(|m| m.video_id.as_str())
            == Some(video_id);
        if !still_current {
            return;
        }
        if self.music_controller {
            self.audio.music_play_at(0);
            self.music_last_sync = Instant::now();
            self.music_broadcast(MUSIC_PLAY, 0);
            self.notify(format!("Now playing \"{title}\""));
        } else if let Some(pending) = self.music_pending_remote.take() {
            if pending.video_id == video_id {
                self.apply_remote_transport(&pending);
            }
        }
    }

    fn music_start_track(&mut self, video_id: String, title: String, duration_ms: u64) {
        self.music_error = None;
        self.music_track = Some(MusicTrackMeta {
            video_id: video_id.clone(),
            title: title.clone(),
            duration_ms,
        });
        self.music_controller = true;
        self.music_pending_remote = None;
        self.audio.music_stop();
        self.music_broadcast(MUSIC_LOAD, 0);
        if video_id.starts_with("file:") {
            if let Some(path) = self.music_files.get(&video_id).cloned() {
                self.music_load_local_file(&video_id, &title, &path);
            } else {
                self.notify(format!(
                    "\"{title}\" is a hosted file that is no longer available — ask the host to share it again."
                ));
            }
            return;
        }
        self.ensure_music_download(&video_id, &title, duration_ms, false);
        self.notify(format!("Loading \"{title}\" for the squad…"));
    }

    fn music_queue_add(&mut self, item: MusicQueueItem) {
        if !item.video_id.starts_with("file:")
            && !crate::music::valid_video_id(&item.video_id)
        {
            self.notify("That track has no valid video id");
            return;
        }
        if self.music_queue.len() >= 50 {
            self.notify("The queue is full (50 tracks)");
            return;
        }
        if !item.video_id.starts_with("file:") {
            // Fetch ahead so the transition to the next track is quick.
            self.ensure_music_download(
                &item.video_id,
                &item.title,
                item.duration_ms,
                true,
            );
        }
        self.notify(format!("Queued \"{}\" next", item.title));
        self.music_queue.push(item);
    }

    /// Pop the next queued track and start it. Returns false when empty.
    fn music_advance_queue(&mut self) -> bool {
        while !self.music_queue.is_empty() {
            let item = self.music_queue.remove(0);
            if item.video_id.starts_with("file:") && !self.music_files.contains_key(&item.video_id)
            {
                continue;
            }
            self.music_start_track(item.video_id, item.title, item.duration_ms);
            return true;
        }
        false
    }

    /// Called from the tick loop when the current track reached its end.
    fn music_maybe_auto_advance(&mut self) {
        if !self.music_controller || self.music_queue.is_empty() {
            return;
        }
        let snap = self.audio.music_snapshot();
        let current = self
            .music_track
            .as_ref()
            .map(|m| m.video_id.as_str())
            == Some(snap.video_id.as_str());
        let ended = snap.loaded
            && !snap.playing
            && snap.duration_ms > 0
            && snap.position_ms.saturating_add(750) >= snap.duration_ms
            && current;
        if ended && self.music_last_advance.elapsed() >= Duration::from_secs(1) {
            self.music_last_advance = Instant::now();
            self.music_advance_queue();
        }
    }

    /// Share a local file with the squad. Audio files play as a synced group
    /// track; everything else is shared through chat so peers can download it.
    fn host_local_file(&mut self, path: PathBuf) {
        if !path.is_file() {
            self.notify("That is not a file");
            return;
        }
        if !is_supported_music_file(&path) {
            self.share_media_path(path);
            return;
        }
        let hash = match hash_file(&path) {
            Ok(h) => h,
            Err(e) => {
                self.notify(format!("Could not read that file: {e}"));
                return;
            }
        };
        let id = music_file_id(&hash);
        let title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Local audio")
            .to_string();
        self.music_files.insert(id.clone(), path.clone());
        // Announce the file before the music control so peers can start
        // fetching it; it also shows up as a downloadable chat attachment.
        self.share_media_path(path);
        self.music_start_track(id, title, 0);
    }

    fn handle_remote_music(&mut self, ev: ReceivedMusicEvent) {
        let last = self.music_applied.get(&ev.addr).copied().unwrap_or(0);
        if ev.seq <= last {
            return;
        }
        self.music_applied.insert(ev.addr, ev.seq);
        match ev.action {
            MUSIC_LOAD => {
                self.music_track = Some(MusicTrackMeta {
                    video_id: ev.video_id.clone(),
                    title: ev.title.clone(),
                    duration_ms: ev.duration_ms,
                });
                self.music_controller = false;
                self.music_pending_remote = None;
                self.music_pending_file = None;
                self.audio.music_stop();
                // Someone else is driving now; our old queue belongs to the
                // previous DJ and must not auto-advance over their track.
                self.music_queue.clear();
                if ev.video_id.starts_with("file:") {
                    if let Some(path) = self.music_files.get(&ev.video_id).cloned() {
                        self.music_load_local_file(&ev.video_id, &ev.title, &path);
                        self.notify(format!("{} queued \"{}\"", ev.sender_name, ev.title));
                    } else {
                        // The file transfer is still in flight; play it as
                        // soon as the ChatMedia event lands.
                        self.music_pending_file = Some(MusicQueueItem {
                            video_id: ev.video_id.clone(),
                            title: ev.title.clone(),
                            duration_ms: ev.duration_ms,
                        });
                        self.notify(format!(
                            "{} is sending \"{}\" — it will play when the download finishes…",
                            ev.sender_name, ev.title
                        ));
                    }
                } else {
                    self.ensure_music_download(
                        &ev.video_id,
                        &ev.title,
                        ev.duration_ms,
                        false,
                    );
                    self.notify(format!("{} queued \"{}\"", ev.sender_name, ev.title));
                }
            }
            MUSIC_PLAY | MUSIC_PAUSE | MUSIC_SEEK => {
                let loaded_id = self.audio.music_snapshot().video_id;
                if loaded_id == ev.video_id && !loaded_id.is_empty() {
                    self.apply_remote_transport(&ev);
                } else {
                    // Play/pause/seek beat the download: apply when ready.
                    self.music_pending_remote = Some(ev.clone());
                    if self
                        .music_track
                        .as_ref()
                        .map(|m| m.video_id.as_str())
                        != Some(ev.video_id.as_str())
                    {
                        self.music_track = Some(MusicTrackMeta {
                            video_id: ev.video_id.clone(),
                            title: ev.title.clone(),
                            duration_ms: ev.duration_ms,
                        });
                    }
                    if ev.video_id.starts_with("file:") {
                        if let Some(path) = self.music_files.get(&ev.video_id).cloned() {
                            self.music_load_local_file(&ev.video_id, &ev.title, &path);
                        }
                    } else {
                        self.ensure_music_download(
                            &ev.video_id,
                            &ev.title,
                            ev.duration_ms,
                            false,
                        );
                    }
                }
            }
            MUSIC_STOP => {
                self.music_track = None;
                self.music_controller = false;
                self.music_pending_remote = None;
                self.music_pending_file = None;
                self.audio.music_stop();
            }
            _ => {}
        }
    }

    fn apply_remote_transport(&mut self, ev: &ReceivedMusicEvent) {
        if ev.duration_ms > 0 {
            if let Some(meta) = self.music_track.as_mut() {
                if meta.video_id == ev.video_id && meta.duration_ms == 0 {
                    meta.duration_ms = ev.duration_ms;
                }
            }
        }
        match ev.action {
            MUSIC_PLAY => {
                let pos = self.music_adjusted_position(ev);
                let snap = self.audio.music_snapshot();
                // Periodic syncs from the controller: only nudge on drift.
                if snap.playing && snap.position_ms.abs_diff(pos) < 400 {
                    return;
                }
                self.audio.music_play_at(pos);
            }
            MUSIC_PAUSE => self.audio.music_pause_at(Some(ev.position_ms)),
            MUSIC_SEEK => {
                let snap = self.audio.music_snapshot();
                let pos = if snap.playing {
                    self.music_adjusted_position(ev)
                } else {
                    ev.position_ms
                };
                self.audio.music_seek(pos);
            }
            _ => {}
        }
    }

    fn handle_music_downloaded(&mut self, done: MusicDownloadDone) {
        self.music_inflight.remove(&done.video_id);
        self.music_download_progress.remove(&done.video_id);
        let path = match done.result {
            Ok(p) => p,
            Err(e) => {
                self.music_error = Some(format!("Music download failed: {e}"));
                self.notify(format!("Music download failed: {e}"));
                if self
                    .music_pending_remote
                    .as_ref()
                    .map(|p| p.video_id.as_str())
                    == Some(done.video_id.as_str())
                {
                    self.music_pending_remote = None;
                }
                return;
            }
        };
        let pcm = match self.load_music_pcm(&path) {
            Ok(p) => p,
            Err(e) => {
                self.music_error = Some(format!("Music decode failed: {e}"));
                self.notify(format!("Music decode failed: {e}"));
                return;
            }
        };
        let title = if done.title.is_empty() {
            done.video_id.clone()
        } else {
            done.title.clone()
        };
        let still_current = self
            .music_track
            .as_ref()
            .map(|m| m.video_id.as_str())
            == Some(done.video_id.as_str());
        if done.prefetch && !still_current {
            // Fetched ahead for the queue: it is already decoded into the PCM
            // cache, so leave whatever is playing untouched. It becomes a
            // cache hit when its turn comes.
            return;
        }
        self.audio.music_stop();
        self.audio.music_load(&done.video_id, &title, pcm);
        if still_current && done.duration_ms > 0 {
            if let Some(meta) = self.music_track.as_mut() {
                if meta.duration_ms == 0 {
                    meta.duration_ms = done.duration_ms;
                }
            }
        }
        if self.music_controller && still_current {
            self.audio.music_play_at(0);
            self.music_last_sync = Instant::now();
            self.music_broadcast(MUSIC_PLAY, 0);
            self.notify(format!("Now playing \"{title}\""));
        } else if let Some(pending) = self.music_pending_remote.take() {
            if pending.video_id == done.video_id {
                self.apply_remote_transport(&pending);
            }
        }
    }

    fn handle_picked(&mut self, kind: FileKind, path: PathBuf) {
        match kind {
            FileKind::Sound => match self.media.import_sound(&path) {
                Ok(_) => {
                    self.refresh_media();
                    self.broadcast_inventory_if_enabled();
                    self.notify("Sound added to soundboard");
                }
                Err(err) => self.notify(err),
            },
            FileKind::Sticker => match self.media.import_sticker(&path) {
                Ok(dest) => {
                    let entry = StickerEntry {
                        name: dest
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("sticker")
                            .to_string(),
                        path: dest.clone(),
                        ext: ext_of(&dest),
                    };
                    let mut accepted = false;
                    match self.media.load_sticker(&entry) {
                        Ok(sticker) => {
                            accepted = true;
                            self.notify(format!(
                                "Sticker added: {} ({})",
                                entry.name,
                                format_size(sticker.wire_bytes.len() as u64)
                            ))
                        }
                        Err(err) => {
                            let _ = self.media.delete_file(&dest);
                            self.notify(format!("Sticker rejected: {err}"));
                        }
                    }
                    self.refresh_media();
                    if accepted {
                        self.broadcast_inventory_if_enabled();
                    }
                }
                Err(err) => self.notify(err),
            },
            FileKind::ChatMedia => self.share_media_path(path),
        }
    }

    fn share_media_path(&mut self, path: PathBuf) {
        let Ok(meta) = std::fs::metadata(&path) else {
            self.notify("Could not read that file");
            return;
        };
        if !meta.is_file() {
            self.notify("That is not a file");
            return;
        }
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let ext = ext_of(&path);
        let size = meta.len();
        let is_image = FileKind::is_image_name(&ext);
        let _ = self.net.cmd_tx.send(NetCommand::ShareFileFromPath {
            kind: FileKind::ChatMedia,
            name: name.clone(),
            ext: ext.clone(),
            path: path.clone(),
        });
        let sender = self.config.display_name.clone();
        self.append_chat(
            sender,
            true,
            ChatBody::Media {
                name: format!("{name}.{ext}"),
                path,
                size,
                is_image,
            },
        );
        self.notify(format!(
            "Sharing {name}.{ext} · {} · no size limit",
            format_size(size)
        ));
    }

    /// Let the user pick where to save a received file (native save dialog),
    /// then copy the already-downloaded file there.
    fn apply_hosted_files(&mut self) {
        let _ = self.net.cmd_tx.send(NetCommand::SetHostedFiles(self.hosted_files.clone()));
        let total: u64 = self.hosted_files.iter().map(|f| f.size).sum();
        if self.hosted_files.is_empty() {
            self.notify("Stopped hosting files");
        } else {
            self.notify(format!(
                "Hosting {} file{} ({}) for peers to download",
                self.hosted_files.len(),
                if self.hosted_files.len() == 1 { "" } else { "s" },
                format_size(total)
            ));
        }
    }

    /// Collect every regular file under a picked file/folder for hosting.
    /// Relative names keep the picked folder as their top component.
    fn host_pick_path(&mut self, root: &Path, is_dir: bool) {
        let mut found: Vec<crate::net::HostedFileEntry> = Vec::new();
        let mut skipped = 0usize;
        let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
        while let Some(p) = stack.pop() {
            if p.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&p) {
                    let mut items: Vec<PathBuf> =
                        entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
                    items.sort();
                    stack.extend(items.into_iter().rev());
                }
            } else if p.is_file() {
                let rel_path = if is_dir {
                    let parent = root.parent().unwrap_or(Path::new(""));
                    p.strip_prefix(parent).unwrap_or(&p).to_path_buf()
                } else {
                    PathBuf::from(p.file_name().unwrap_or_default())
                };
                let rel = rel_path
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                // The wire label caps at ~150 chars; skip deeper/longer paths.
                if rel.is_empty() || rel.len() > 150 {
                    skipped += 1;
                    continue;
                }
                if let Ok(meta) = std::fs::metadata(&p) {
                    found.push(crate::net::HostedFileEntry {
                        name: rel,
                        path: p.clone(),
                        size: meta.len(),
                    });
                }
            }
            if found.len() >= 5000 {
                break;
            }
        }
        found.sort_by(|a, b| a.name.cmp(&b.name));
        found.dedup_by(|a, b| a.name == b.name);
        let had = self.hosted_files.len();
        for entry in found {
            if !self.hosted_files.iter().any(|f| f.name == entry.name) {
                self.hosted_files.push(entry);
            }
        }
        self.hosted_files.sort_by(|a, b| a.name.cmp(&b.name));
        let added = self.hosted_files.len() - had;
        self.apply_hosted_files();
        if added == 0 {
            self.notify("No new files to host (already hosted, or none found)");
        }
        if skipped > 0 {
            self.notify(format!("Skipped {skipped} file(s) with over-long paths"));
        }
    }

    fn spawn_host_picker(&self, is_dir: bool) {
        let tx = self.ui_tx.clone();
        std::thread::Builder::new()
            .name("tailvoice-host-dialog".into())
            .spawn(move || {
                let dialog = rfd::FileDialog::new()
                    .set_title(if is_dir { "Host a folder" } else { "Host a file" });
                let picked = if is_dir { dialog.pick_folder() } else { dialog.pick_file() };
                if let Some(path) = picked {
                    let _ = tx.send(UiEvent::HostPicked { path, is_dir });
                }
            })
            .ok();
    }

    fn spawn_save_file_dialog(&self, src: PathBuf) {
        let tx = self.ui_tx.clone();
        std::thread::Builder::new()
            .name("tailvoice-save-dialog".into())
            .spawn(move || {
                let file_name = src
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file")
                    .to_string();
                let dest = rfd::FileDialog::new()
                    .set_title("Save file")
                    .set_file_name(&file_name)
                    .save_file();
                let message = match dest {
                    Some(dest) => match std::fs::copy(&src, &dest) {
                        Ok(_) => format!("Saved copy to {}", dest.display()),
                        Err(e) => format!("Save failed: {e}"),
                    },
                    None => "Save cancelled".to_string(),
                };
                let _ = tx.send(UiEvent::Notice { message });
            })
            .ok();
    }

    fn spawn_picker(&self, kind: FileKind, multiple: bool) {
        let tx = self.ui_tx.clone();
        std::thread::Builder::new()
            .name("tailvoice-file-dialog".into())
            .spawn(move || {
                let dialog = rfd::FileDialog::new();
                let dialog = match kind {
                    FileKind::Sound => dialog.add_filter(
                        "Audio",
                        &["wav", "mp3", "ogg", "flac", "m4a", "aac", "opus"],
                    ),
                    FileKind::Sticker => dialog.add_filter(
                        "Images",
                        &["png", "jpg", "jpeg", "jpe", "jfif", "gif", "webp", "bmp"],
                    ),
                    FileKind::ChatMedia => dialog,
                };
                let picked = if multiple {
                    dialog.pick_files()
                } else {
                    dialog.pick_file().map(|p| vec![p])
                };
                if let Some(paths) = picked {
                    for path in paths {
                        let _ = tx.send(UiEvent::Picked {
                            kind,
                            path: path.clone(),
                        });
                    }
                }
            })
            .ok();
    }

    fn peers(&self) -> Vec<PeerInfo> {
        self.net.peers_snapshot.lock().unwrap().clone()
    }

    fn roster(&self) -> Vec<RosterView> {
        let peers = self.peers();
        let mut used = vec![false; peers.len()];
        let mut out = Vec::new();

        if let Some(group) = self.config.groups.get(self.active_group_idx()) {
            for member in &group.members {
                let parsed = member.addr.parse::<SocketAddr>().ok();
                let idx = peers.iter().position(|peer| {
                    peer.addr == parsed.unwrap_or_else(|| "0.0.0.0:0".parse().unwrap())
                        || peer.addr.to_string() == member.addr
                        || (!member.name.trim().is_empty()
                            && peer.name.eq_ignore_ascii_case(member.name.trim()))
                });
                if let Some(idx) = idx {
                    used[idx] = true;
                }
                let (name, addr, connected, speaking, rtt_ms) = match idx {
                    Some(idx) => {
                        let peer = &peers[idx];
                        (
                            peer.name.clone(),
                            Some(peer.addr),
                            peer.connected,
                            peer.connected && self.audio.is_peer_speaking(&peer.addr),
                            peer.rtt_ms,
                        )
                    }
                    None => (member.name.clone(), parsed, false, false, None),
                };
                let muted = addr
                    .and_then(|addr| self.peer_mutes.get(&addr).copied())
                    .unwrap_or(false);
                out.push(RosterView {
                    badge: make_badge(&name),
                    name,
                    addr: addr.map(|a| a.to_string()),
                    connected,
                    speaking,
                    muted,
                    volume: addr
                        .and_then(|addr| self.peer_volumes.get(&addr).copied())
                        .unwrap_or(1.0),
                    rtt_ms,
                    saved: true,
                });
            }
        }

        for (idx, peer) in peers.iter().enumerate() {
            if used[idx] {
                continue;
            }
            out.push(RosterView {
                name: peer.name.clone(),
                badge: make_badge(&peer.name),
                addr: Some(peer.addr.to_string()),
                connected: peer.connected,
                speaking: peer.connected && self.audio.is_peer_speaking(&peer.addr),
                muted: self.peer_mutes.get(&peer.addr).copied().unwrap_or(false),
                volume: self.peer_volumes.get(&peer.addr).copied().unwrap_or(1.0),
                rtt_ms: peer.rtt_ms,
                saved: false,
            });
        }
        out
    }

    fn snapshot(&self, include_chats: bool) -> Snapshot {
        let now = Instant::now();
        let peers: Vec<PeerView> = self
            .peers()
            .into_iter()
            .map(|p| PeerView {
                speaking: p.connected && self.audio.is_peer_speaking(&p.addr),
                soundboarding: p.connected && self.audio.is_peer_soundboarding(&p.addr),
                muted: self.peer_mutes.get(&p.addr).copied().unwrap_or(false),
                volume: self.peer_volumes.get(&p.addr).copied().unwrap_or(1.0),
                addr: p.addr.to_string(),
                name: p.name,
                connected: p.connected,
                rtt_ms: p.rtt_ms,
                last_seen_ms: p.last_seen_ms,
                screen_sharing: p.screen_sharing,
                screen_video: p.screen_video,
                screen_width: p.screen_width,
                screen_height: p.screen_height,
            })
            .collect();

        let sounds = self
            .sounds
            .iter()
            .map(|s| ItemView {
                name: s.name.clone(),
                path: s.path.to_string_lossy().into_owned(),
                ext: ext_of(&s.path),
            })
            .collect();
        let stickers = self
            .stickers
            .iter()
            .map(|s| ItemView {
                name: s.name.clone(),
                path: s.path.to_string_lossy().into_owned(),
                ext: s.ext.clone(),
            })
            .collect();

        let toast = self
            .toast
            .as_ref()
            .filter(|(_, at)| now.duration_since(*at) < TOAST_TTL)
            .map(|(msg, _)| msg.clone());

        let hotkeys = self
            .hotkey_status
            .lock()
            .unwrap()
            .clone()
            .map(|status| {
                let guard = status.lock().unwrap();
                HotkeyStatusView {
                    global_hotkey_active: guard.global_hotkey_active,
                    evdev_devices_opened: guard.evdev_devices_opened,
                    evdev_permission_denied: guard.evdev_permission_denied,
                }
            })
            .unwrap_or_default();

        let audio = self.audio_status.lock().unwrap().clone();

        let msnap = self.audio.music_snapshot();
        let music = MusicView {
            track: self.music_track.as_ref().map(|m| MusicTrackView {
                video_id: m.video_id.clone(),
                title: if msnap.loaded && !msnap.title.is_empty() {
                    msnap.title.clone()
                } else {
                    m.title.clone()
                },
                playing: msnap.playing,
                loaded: msnap.loaded && msnap.video_id == m.video_id,
                downloading: self.music_inflight.contains(&m.video_id),
                download_progress: if self.music_inflight.contains(&m.video_id) {
                    self.music_download_progress.get(&m.video_id).copied()
                } else {
                    None
                },
                position_ms: if msnap.video_id == m.video_id {
                    msnap.position_ms
                } else {
                    0
                },
                duration_ms: if msnap.duration_ms > 0 && msnap.video_id == m.video_id {
                    msnap.duration_ms
                } else {
                    m.duration_ms
                },
            }),
            results: self
                .music_results
                .iter()
                .map(|r| YtResultView {
                    video_id: r.id.clone(),
                    title: r.title.clone(),
                    author: r.author.clone(),
                    duration_ms: r.duration_secs.saturating_mul(1000),
                })
                .collect(),
            searching: self.music_searching,
            yt_dlp_available: self.music_yt_dlp,
            error: self.music_error.clone(),
            queue: self
                .music_queue
                .iter()
                .map(|item| MusicQueueView {
                    video_id: item.video_id.clone(),
                    title: item.title.clone(),
                    duration_ms: item.duration_ms,
                    available: !item.video_id.starts_with("file:")
                        || self.music_files.contains_key(&item.video_id),
                })
                .collect(),
        };

        let screen = {
            let mut shares: Vec<ScreenShareView> = Vec::new();
            let mut store = self.frame_store.lock().unwrap();
            if self.screen_sharing && self.screen_video {
                if let Some(f) = store.get_mut("local") {
                    shares.push(ScreenShareView {
                        key: "local".into(),
                        name: "You".into(),
                        width: f.width,
                        height: f.height,
                        video: true,
                        jpeg: f.jpeg.take(),
                    });
                } else {
                    shares.push(ScreenShareView {
                        key: "local".into(),
                        name: "You".into(),
                        width: 0,
                        height: 0,
                        video: true,
                        jpeg: None,
                    });
                }
            }
            for peer in &peers {
                if peer.connected && peer.screen_sharing {
                    let key = peer.addr.clone();
                    let jpeg = store.get_mut(key.as_str()).and_then(|f| f.jpeg.take());
                    shares.push(ScreenShareView {
                        key,
                        name: peer.name.clone(),
                        width: peer.screen_width,
                        height: peer.screen_height,
                        video: peer.screen_video,
                        jpeg,
                    });
                }
            }
            ScreenView {
                sharing: self.screen_sharing,
                video: self.screen_video,
                audio: self.screen_audio,
                shares,
                sources: self.screen_sources.clone(),
            }
        };

        Snapshot {
            config: self.config.clone(),
            active_group: self.active_group_idx(),
            peers,
            roster: self.roster(),
            sounds,
            stickers,
            devices: DevicesView {
                inputs: self.input_devices.clone(),
                outputs: self.output_devices.clone(),
            },
            paths: PathsView {
                config_dir: self
                    .paths
                    .config_file
                    .parent()
                    .unwrap_or(Path::new("."))
                    .to_string_lossy()
                    .into_owned(),
                chat_dir: self.paths.chat_dir.to_string_lossy().into_owned(),
                music_dir: self.paths.music_dir.to_string_lossy().into_owned(),
                media_dir: self.paths.media_dir.to_string_lossy().into_owned(),
                sounds_dir: self.paths.sounds_dir.to_string_lossy().into_owned(),
                stickers_dir: self.paths.stickers_dir.to_string_lossy().into_owned(),
                cache_dir: self.paths.cache_dir.to_string_lossy().into_owned(),
            },
            status: StatusView {
                muted: self.audio.muted.load(Ordering::Relaxed),
                deafened: self.audio.deafened.load(Ordering::Relaxed),
                ptt_held: self.audio.ptt_held.load(Ordering::Relaxed),
                transmitting: self.audio.mic_transmitting.load(Ordering::Relaxed),
                mic_level: self.audio.mic_level(),
                toast,
                quick_bar_open: self.quick_bar_open,
                bound_port: self.net.bound_port,
                tailscale_ip: self.net.tailscale_ip.clone(),
                bind_error: self.net.bind_error.clone(),
                audio,
                hotkeys,
            },
            chat_revision: self.chat_revision,
            chats: include_chats.then(|| self.chats.clone()),
            music,
            screen,
            files: FilesView {
                mine: self
                    .hosted_files
                    .iter()
                    .map(|f| HostedView {
                        name: f.name.clone(),
                        path: f.path.to_string_lossy().into_owned(),
                        size: f.size,
                    })
                    .collect(),
                peers: self
                    .peers()
                    .into_iter()
                    .filter(|p| p.connected && !p.hosted.is_empty())
                    .map(|p| PeerFilesView {
                        name: p.name.clone(),
                        addr: p.addr.to_string(),
                        files: p
                            .hosted
                            .iter()
                            .map(|(name, size)| HostedView {
                                name: name.clone(),
                                path: String::new(),
                                size: *size,
                            })
                            .collect(),
                    })
                    .collect(),
            },
        }
    }

    // ----- command dispatch -------------------------------------------------

    fn dispatch(&mut self, name: &str, args: Value) -> Result<(), String> {
        let s = |key: &str| -> Result<String, String> {
            args.get(key)
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .ok_or_else(|| format!("missing string argument '{key}'"))
        };
        let f = |key: &str| -> Result<f32, String> {
            args.get(key)
                .and_then(Value::as_f64)
                .map(|v| v as f32)
                .ok_or_else(|| format!("missing number argument '{key}'"))
        };
        let u = |key: &str| -> Result<usize, String> {
            args.get(key)
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .ok_or_else(|| format!("missing integer argument '{key}'"))
        };
        let b = |key: &str| -> Result<bool, String> {
            args.get(key)
                .and_then(Value::as_bool)
                .ok_or_else(|| format!("missing boolean argument '{key}'"))
        };
        let addr = |key: &str| -> Result<SocketAddr, String> {
            s(key)?
                .parse()
                .map_err(|_| format!("invalid peer address in '{key}'"))
        };

        match name {
            "select_group" => self.select_group(u("index")?),
            "add_group" => {
                let group = s("name")?.trim().to_string();
                if group.is_empty() {
                    return Err("Give the squad a name first".into());
                }
                self.config
                    .groups
                    .push(PeerGroup::new(group.clone(), Vec::new()));
                self.select_group(self.config.groups.len() - 1);
                self.notify(format!("Created squad {group}"));
            }
            "remove_group" => {
                let idx = u("index")?;
                if self.config.groups.len() > 1 && idx < self.config.groups.len() {
                    let removed = self.config.groups.remove(idx);
                    let next = if self.config.selected_group >= self.config.groups.len() {
                        self.config.groups.len() - 1
                    } else if self.config.selected_group > idx {
                        self.config.selected_group - 1
                    } else {
                        self.config.selected_group
                    };
                    self.select_group(next);
                    self.notify(format!("Removed squad {}", removed.name));
                }
            }
            "add_member" => {
                let addr = s("addr")?.trim().to_string();
                if addr.is_empty() {
                    return Err("Enter a Tailscale IP or hostname first".into());
                }
                let name = {
                    let raw = s("name")?;
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        addr.clone()
                    } else {
                        trimmed.to_string()
                    }
                };
                let idx = self.active_group_idx();
                if let Some(group) = self.config.groups.get_mut(idx) {
                    group.members.push(SavedPeer {
                        name: name.clone(),
                        addr: addr.clone(),
                    });
                }
                let _ = self.net.cmd_tx.send(NetCommand::ConnectPeer {
                    addr_str: addr.clone(),
                    manual: true,
                });
                self.mark_dirty();
                self.notify(format!("Added {name} ({addr})"));
            }
            "remove_member" => {
                let group_idx = u("group")?;
                let member_idx = u("member")?;
                if let Some(group) = self.config.groups.get_mut(group_idx) {
                    if member_idx < group.members.len() {
                        let removed = group.members.remove(member_idx);
                        self.mark_dirty();
                        self.notify(format!("Removed {}", removed.name));
                    }
                }
            }
            "connect_peer" => {
                let addr = s("addr")?;
                let _ = self.net.cmd_tx.send(NetCommand::ConnectPeer {
                    addr_str: addr.clone(),
                    manual: true,
                });
                self.notify(format!("Connecting to {addr}"));
            }
            "disconnect_peer" => {
                let addr = addr("addr")?;
                let _ = self.net.cmd_tx.send(NetCommand::RemovePeer { addr });
                self.notify(format!("Disconnected {addr}"));
            }
            "ping_peer" => {
                let addr = addr("addr")?;
                let _ = self.net.cmd_tx.send(NetCommand::PingPeer { addr });
            }
            "toggle_peer_mute" => {
                let addr = addr("addr")?;
                let next = !self.peer_mutes.get(&addr).copied().unwrap_or(false);
                self.peer_mutes.insert(addr, next);
                self.audio.set_peer_muted(addr, next);
                self.audio.set_peer_soundboard_muted(addr, next);
                self.audio.set_peer_screen_muted(addr, next);
            }
            "set_peer_volume" => {
                let addr = addr("addr")?;
                // Accept both { volume } (current UI) and legacy { value }.
                let volume = f("volume").or_else(|_| f("value"))?.clamp(0.0, 2.0);
                self.peer_volumes.insert(addr, volume);
                self.audio.set_peer_volume(addr, volume);
            }
            "send_chat" => self.send_chat(s("text")?),
            "play_sound" => {
                let q = s("name")?;
                self.play_sound_query(&q);
            }
            "send_sticker" => {
                let q = s("name")?;
                self.send_sticker_query(&q);
            }
            "quick_play" => {
                let q = s("query")?.trim().to_string();
                if q.is_empty() {
                    return Ok(());
                }
                if self.media.find_sticker(&q).is_some() {
                    self.send_sticker_query(&q);
                } else if self.media.find_sound(&q).is_some() {
                    self.play_sound_query(&q);
                } else {
                    self.notify(format!("No sound or sticker matches '{q}'"));
                }
            }
            "stop_sounds" => {
                self.audio.stop_all_sounds();
                self.notify("Stopped all soundboard clips");
            }
            "host_pick_file" => self.spawn_host_picker(false),
            "host_pick_folder" => self.spawn_host_picker(true),
            "host_remove" => {
                let name = s("name")?;
                let prefix = format!("{}/", name.trim_end_matches('/'));
                let before = self.hosted_files.len();
                self.hosted_files.retain(|f| f.name != name && !f.name.starts_with(&prefix));
                if self.hosted_files.len() == before {
                    return Err("That file is not hosted".into());
                }
                self.apply_hosted_files();
            }
            "host_clear" => {
                self.hosted_files.clear();
                self.apply_hosted_files();
            }
            "download_hosted" => {
                let peer = addr("addr")?;
                let name = s("name")?;
                let _ = self.net.cmd_tx.send(NetCommand::RequestHostedFile { addr: peer, name: name.clone() });
                self.notify(format!("Downloading {name} \u{2026} it will appear in chat when it arrives"));
            }
            "pick_files" => {
                let kind = file_kind_from_str(&s("kind")?).ok_or("unknown file kind")?;
                let multiple = args
                    .get("multiple")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                self.spawn_picker(kind, multiple);
            }
            "import_paths" => {
                let kind = file_kind_from_str(&s("kind")?).ok_or("unknown file kind")?;
                if let Some(paths) = args.get("paths").and_then(Value::as_array) {
                    for path in paths.iter().filter_map(Value::as_str) {
                        self.handle_picked(kind, PathBuf::from(path));
                    }
                }
            }
            "share_media" => {
                if let Some(paths) = args.get("paths").and_then(Value::as_array) {
                    for path in paths.iter().filter_map(Value::as_str) {
                        self.share_media_path(PathBuf::from(path));
                    }
                }
            }
            "delete_media" => {
                let path = PathBuf::from(s("path")?);
                match self.media.delete_file(&path) {
                    Ok(()) => {
                        self.refresh_media();
                        self.broadcast_inventory_if_enabled();
                        self.notify("Removed media file");
                    }
                    Err(err) => return Err(err),
                }
            }
            "rename_sound" => {
                let path = PathBuf::from(s("path")?);
                let name = s("name")?;
                match self.media.rename_sound(&path, &name) {
                    Ok(dest) => {
                        self.refresh_media();
                        self.broadcast_inventory_if_enabled();
                        let label = dest
                            .file_stem()
                            .and_then(|stem| stem.to_str())
                            .unwrap_or("sound");
                        self.notify(format!("Renamed sound to {label}"));
                    }
                    Err(err) => return Err(err),
                }
            }
            "open_path" => {
                let _ = open::that(PathBuf::from(s("path")?));
            }
            "open_url" => {
                let _ = open::that(s("url")?);
            }
            "toggle_mute" => {
                let prev = self.audio.muted.load(Ordering::Relaxed);
                self.audio.muted.store(!prev, Ordering::Relaxed);
            }
            "toggle_deafen" => {
                let prev = self.audio.deafened.load(Ordering::Relaxed);
                self.audio.deafened.store(!prev, Ordering::Relaxed);
            }
            "set_quick_bar" => {
                self.quick_bar_open = b("open")?;
            }
            "set_theme" => {
                let theme = theme_from_str(&s("theme")?).ok_or("unknown theme")?;
                self.config.theme = theme;
                self.mark_dirty();
                self.notify(format!("Theme: {}", theme.label()));
            }
            "set_display_name" => {
                let raw = s("name")?;
                let name = raw.trim();
                let name = if name.is_empty() {
                    "Player".to_string()
                } else {
                    name.to_string()
                };
                self.config.display_name = name.clone();
                let _ = self.net.cmd_tx.send(NetCommand::SetDisplayName(name));
                self.mark_dirty();
                self.notify(format!("Display name set to {}", self.config.display_name));
            }
            "set_input_device" => {
                let selected = s("device")?;
                self.config.input_device = if selected == SYSTEM_DEFAULT {
                    None
                } else {
                    Some(selected)
                };
                self.mark_dirty();
                self.restart_audio();
                self.notify("Input device updated");
            }
            "set_output_device" => {
                let selected = s("device")?;
                self.config.output_device = if selected == SYSTEM_DEFAULT {
                    None
                } else {
                    Some(selected)
                };
                self.mark_dirty();
                self.restart_audio();
                self.notify("Output device updated");
            }
            "refresh_devices" => {
                self.input_devices = list_input_devices();
                self.output_devices = list_output_devices();
                self.notify("Audio device list refreshed");
            }
            "set_audio" => {
                let field = s("field")?;
                let value = f("value")?;
                match field.as_str() {
                    "vad_threshold" => self.config.vad_threshold = value.clamp(0.001, 0.25),
                    "mic_gain" => self.config.mic_gain = value.clamp(0.0, 3.0),
                    "master_voice_volume" => {
                        self.config.master_voice_volume = value.clamp(0.0, 2.0)
                    }
                    "local_soundboard_volume" => {
                        self.config.local_soundboard_volume = value.clamp(0.0, 2.0)
                    }
                    "remote_soundboard_volume" => {
                        self.config.remote_soundboard_volume = value.clamp(0.0, 2.0)
                    }
                    "screen_audio_volume" => {
                        self.config.screen_audio_volume = value.clamp(0.0, 2.0)
                    }
                    "music_volume" => {
                        self.config.music_volume = value.clamp(0.0, 2.0);
                        self.audio.music_set_volume(self.config.music_volume);
                    }
                    _ => return Err(format!("unknown audio field '{field}'")),
                }
                self.sync_audio_settings();
                self.mark_dirty();
            }
            "set_push_to_talk" => {
                self.config.push_to_talk = b("value")?;
                self.sync_audio_settings();
                self.mark_dirty();
            }
            "set_ptt_key" => {
                self.config.ptt_key = s("value")?;
                self.update_hotkeys();
            }
            "set_overlay" => {
                let field = s("field")?;
                match field.as_str() {
                    "enabled" => {
                        self.config.overlay_enabled = b("value")?;
                    }
                    "corner" => {
                        self.config.overlay_corner =
                            corner_from_str(&s("value")?).ok_or("unknown overlay corner")?;
                    }
                    "size" => self.config.overlay_size = f("value")?.round() as u32,
                    "duration_ms" => self.config.overlay_duration_ms = f("value")?.round() as u64,
                    "margin" => self.config.overlay_margin = f("value")?.round() as i32,
                    "show_own_stickers" => self.config.show_own_stickers_in_overlay = b("value")?,
                    _ => return Err(format!("unknown overlay field '{field}'")),
                }
                self.sync_overlay_settings();
                self.mark_dirty();
            }
            "set_auto_sync" => {
                let enabled = b("value")?;
                match s("kind")?.as_str() {
                    "stickers" => {
                        self.config.auto_sync_stickers = enabled;
                        self.auto_sync.stickers.store(enabled, Ordering::Relaxed);
                    }
                    "sounds" => {
                        self.config.auto_sync_sounds = enabled;
                        self.auto_sync.sounds.store(enabled, Ordering::Relaxed);
                    }
                    other => return Err(format!("unknown sync kind '{other}'")),
                }
                self.mark_dirty();
                if enabled {
                    let _ = self.net.cmd_tx.send(NetCommand::BroadcastInventory);
                }
            }
            "set_auto_join" => {
                self.config.auto_join_group = b("value")?;
                self.mark_dirty();
            }
            "broadcast_inventory" => {
                let _ = self.net.cmd_tx.send(NetCommand::BroadcastInventory);
                self.notify("Shared your soundboard & sticker inventory");
            }
            "add_hotkey" => {
                let combo = s("combo")?.trim().to_string();
                if combo.is_empty() {
                    return Err("Enter a key combo like Alt+1 or F8".into());
                }
                let arg = args
                    .get("arg")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let kind = s("kind")?;
                let action = match kind.as_str() {
                    "send_sticker" | "SendSticker" => {
                        if arg.is_empty() {
                            return Err("Enter the sticker name for this hotkey".into());
                        }
                        HotkeyAction::SendSticker(arg)
                    }
                    "play_sound" | "PlaySound" => {
                        if arg.is_empty() {
                            return Err("Enter the sound name for this hotkey".into());
                        }
                        HotkeyAction::PlaySound(arg)
                    }
                    "stop_sounds" | "StopSounds" => HotkeyAction::StopSounds,
                    "toggle_mute" | "ToggleMute" => HotkeyAction::ToggleMute,
                    "toggle_deafen" | "ToggleDeafen" => HotkeyAction::ToggleDeafen,
                    "toggle_quick_bar" | "ToggleQuickBar" => HotkeyAction::ToggleQuickBar,
                    other => return Err(format!("unknown hotkey kind '{other}'")),
                };
                self.config.hotkeys.push(HotkeyBinding { combo, action });
                self.update_hotkeys();
                self.notify("Hotkey added");
            }
            "remove_hotkey" => {
                let idx = u("index")?;
                if idx < self.config.hotkeys.len() {
                    self.config.hotkeys.remove(idx);
                    self.update_hotkeys();
                }
            }
            "list_screen_sources" => {
                if !self.screen_sources_pending {
                    self.screen_sources_pending = true;
                    let tx = self.screen_sources_tx.clone();
                    std::thread::Builder::new()
                        .name("screen-sources".into())
                        .spawn(move || {
                            let _ = tx.send(list_capture_sources());
                        })
                        .ok();
                }
            }
            "start_screen_share" => {
                let video = args.get("video").and_then(Value::as_bool).unwrap_or(true);
                let audio = args.get("audio").and_then(Value::as_bool).unwrap_or(true);
                if let Some(preset) = args.get("quality").and_then(Value::as_str) {
                    if let Some((width, fps, bitrate)) = screen_preset(preset) {
                        self.config.screen_max_width = width;
                        self.config.screen_fps = fps;
                        self.config.screen_bitrate_kbps = bitrate;
                        self.mark_dirty();
                    }
                }
                if self.screen_session.is_some() {
                    self.notify("Already sharing — stop it first");
                    return Ok(());
                }
                let picked = args
                    .get("source")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);
                let picked_label = args
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);
                if let Some(src) = &picked {
                    self.config.screen_source = Some(src.clone());
                    self.config.screen_source_label = picked_label.clone();
                    self.mark_dirty();
                }
                let source = picked.or_else(|| self.config.screen_source.clone());
                self.screen_gen += 1;
                let gen = self.screen_gen;
                let settings = ScreenCaptureSettings {
                    max_width: self.config.screen_max_width,
                    fps: self.config.screen_fps,
                    bitrate_kbps: self.config.screen_bitrate_kbps,
                };
                match start_screen_capture(
                    self.net.cmd_tx.clone(),
                    self.audio_net_tx.clone(),
                    settings,
                    Arc::clone(&self.frame_store),
                    self.screen_status_tx.clone(),
                    video,
                    audio,
                    source,
                    gen,
                ) {
                    Ok(session) => {
                        self.screen_session = Some(session);
                        self.screen_sharing = true;
                        self.screen_video = video;
                        self.screen_audio = audio;
                        let _ = self.net.cmd_tx.send(NetCommand::SetScreenState {
                            sharing: true,
                            video,
                            width: 0,
                            height: 0,
                        });
                        if video {
                            match &self.config.screen_source_label {
                                Some(label) if self.config.screen_source.is_some() => {
                                    self.notify(format!("Sharing {label} with the squad"))
                                }
                                _ => self.notify("Sharing your screen with the squad".to_string()),
                            }
                        } else {
                            self.notify("Sharing your system audio (no video)".to_string());
                        }
                    }
                    Err(e) => self.notify(format!("Screen share failed: {e}")),
                }
            }
            "stop_screen_share" => {
                self.stop_screen_session();
                self.notify("Stopped sharing");
            }
            "set_screen_setting" => {
                let key = s("key")?;
                let value = u("value")?;
                match key.as_str() {
                    "width" => self.config.screen_max_width = (value as u32).clamp(320, 3840),
                    "fps" => self.config.screen_fps = (value as u32).clamp(1, 60),
                    "bitrate" => {
                        self.config.screen_bitrate_kbps = (value as u32).clamp(200, 20_000)
                    }
                    _ => return Err(format!("unknown screen setting '{key}'")),
                }
                self.mark_dirty();
                self.notify("Screen quality saved (applies to your next share)");
            }
            "set_screen_preset" => {
                let preset = s("preset")?;
                let (width, fps, bitrate) = screen_preset(&preset)
                    .ok_or_else(|| format!("unknown screen preset '{preset}'"))?;
                self.config.screen_max_width = width;
                self.config.screen_fps = fps;
                self.config.screen_bitrate_kbps = bitrate;
                self.mark_dirty();
                self.notify(format!(
                    "Screen quality set to {preset} (applies to your next share)"
                ));
            }
            "set_screen_volume" => {
                let volume = f("volume")?.clamp(0.0, 2.0);
                self.config.screen_audio_volume = volume;
                self.sync_audio_settings();
                self.mark_dirty();
            }
            "music_search" => {
                let query = s("query")?;
                if query.trim().is_empty() || self.music_searching {
                    return Ok(());
                }
                self.music_searching = true;
                let tx = self.music_search_tx.clone();
                std::thread::Builder::new()
                    .name("music-search".into())
                    .spawn(move || {
                        let _ = tx.send(crate::music::search_youtube(&query, 8));
                    })
                    .expect("spawn music-search");
            }
            "music_play_result" => {
                let video_id = s("video_id")?;
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("YouTube track")
                    .to_string();
                let duration_ms = args
                    .get("duration_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if !crate::music::valid_video_id(&video_id) {
                    self.notify(
                        "That YouTube result did not include a video id — search again.",
                    );
                    return Ok(());
                }
                self.music_start_track(video_id, title, duration_ms);
            }
            "music_queue_result" => {
                let video_id = s("video_id")?;
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("YouTube track")
                    .to_string();
                let duration_ms = args
                    .get("duration_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.music_queue_add(MusicQueueItem {
                    video_id,
                    title,
                    duration_ms,
                });
            }
            "music_queue_remove" => {
                let index = u("index")? as usize;
                if index < self.music_queue.len() {
                    let item = self.music_queue.remove(index);
                    self.notify(format!("Removed \"{}\" from the queue", item.title));
                }
            }
            "music_queue_clear" => {
                let count = self.music_queue.len();
                self.music_queue.clear();
                if count > 0 {
                    self.notify(format!("Cleared {count} queued track(s)"));
                }
            }
            "music_play_next" => {
                if !self.music_advance_queue() {
                    self.notify("The queue is empty");
                }
            }
            "pick_host_file" => {
                let tx = self.ui_tx.clone();
                std::thread::Builder::new()
                    .name("tailvoice-host-dialog".into())
                    .spawn(move || {
                        if let Some(path) = rfd::FileDialog::new()
                            .set_title("Host a file for the squad")
                            .pick_file()
                        {
                            let _ = tx.send(UiEvent::PickedHost { path });
                        }
                    })
                    .ok();
            }
            "music_toggle_play" => {
                if self.music_track.is_none() {
                    self.notify("No music queued yet");
                    return Ok(());
                }
                let snap = self.audio.music_snapshot();
                if snap.playing {
                    self.audio.music_pause_at(Some(snap.position_ms));
                    self.music_broadcast(MUSIC_PAUSE, snap.position_ms);
                } else if snap.loaded {
                    self.audio.music_play_at(snap.position_ms);
                    self.music_broadcast(MUSIC_PLAY, snap.position_ms);
                } else {
                    self.notify("Still downloading the track…");
                }
            }
            "music_seek" => {
                let position_ms = u("position_ms")? as u64;
                self.audio.music_seek(position_ms);
                if self.music_track.is_some() {
                    self.music_broadcast(MUSIC_SEEK, position_ms);
                }
            }
            "music_stop" => {
                self.audio.music_stop();
                self.music_track = None;
                self.music_controller = false;
                self.music_queue.clear();
                self.music_pending_remote = None;
                self.music_pending_file = None;
                self.music_broadcast(MUSIC_STOP, 0);
            }
            "save_media_file" => {
                let path = PathBuf::from(s("path")?);
                if !path.is_file() {
                    return Err("That file has not finished downloading yet".into());
                }
                self.spawn_save_file_dialog(path);
            }
            "set_music_volume" => {
                // Accept both { volume } (current UI) and legacy { value }.
                let volume = f("volume").or_else(|_| f("value"))?.clamp(0.0, 2.0);
                self.audio.music_set_volume(volume);
                self.config.music_volume = volume;
                self.mark_dirty();
            }
            "set_close_to_tray" => {
                self.config.close_to_tray = b("enabled")?;
                self.mark_dirty();
                self.notify(if self.config.close_to_tray {
                    "Closing the window will hide TailVoice to the tray"
                } else {
                    "Closing the window will quit TailVoice"
                });
            }
            "quit" => {
                FORCE_QUIT.store(true, Ordering::Relaxed);
                let _ = self.audio_ctl.send(AudioCtl::Shutdown);
                self.flush_config(true);
            }
            other => return Err(format!("unknown command '{other}'")),
        }
        Ok(())
    }
}

// ----- startup helpers ------------------------------------------------------

#[allow(clippy::type_complexity)]
fn spawn_audio(
    settings: AudioSettings,
    input: Option<String>,
    output: Option<String>,
    net_tx: Sender<crate::audio::OutboundAudio>,
) -> (
    Arc<AudioShared>,
    Sender<AudioCtl>,
    Arc<Mutex<AudioRuntimeStatus>>,
) {
    let (ctl_tx, ctl_rx) = crossbeam_channel::unbounded::<AudioCtl>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Arc<AudioShared>>();
    let status = Arc::new(Mutex::new(AudioRuntimeStatus::default()));
    let status_thread = Arc::clone(&status);

    std::thread::Builder::new()
        .name("audio-engine".into())
        .spawn(move || {
            let mut engine =
                AudioEngine::start(settings, input.as_deref(), output.as_deref(), net_tx);
            let _ = ready_tx.send(Arc::clone(&engine.shared));
            *status_thread.lock().unwrap() = read_audio_status(&engine);

            while let Ok(ctl) = ctl_rx.recv() {
                match ctl {
                    AudioCtl::Restart {
                        input,
                        output,
                        reply,
                    } => {
                        engine.restart_devices(input.as_deref(), output.as_deref());
                        let state = read_audio_status(&engine);
                        *status_thread.lock().unwrap() = state.clone();
                        let _ = reply.send(state);
                    }
                    AudioCtl::Shutdown => break,
                }
            }
            drop(engine);
        })
        .expect("spawn audio engine thread");

    let shared = ready_rx.recv().expect("audio engine failed to initialise");
    (shared, ctl_tx, status)
}

#[allow(clippy::type_complexity)]
fn spawn_hotkeys(
    bindings: Vec<HotkeyBinding>,
    ptt_key: String,
    cmd_tx: Sender<AppCommand>,
    audio: Arc<AudioShared>,
) -> (
    Sender<HotkeyCtl>,
    Arc<Mutex<Option<Arc<Mutex<HotkeyRuntimeStatus>>>>>,
) {
    let (ctl_tx, ctl_rx) = crossbeam_channel::unbounded::<HotkeyCtl>();
    let slot: Arc<Mutex<Option<Arc<Mutex<HotkeyRuntimeStatus>>>>> = Arc::new(Mutex::new(None));
    let slot_thread = Arc::clone(&slot);

    std::thread::Builder::new()
        .name("hotkey-controller".into())
        .spawn(move || {
            let mut controller = HotkeyController::start(bindings, ptt_key, cmd_tx, audio);
            *slot_thread.lock().unwrap() = Some(Arc::clone(&controller.status));
            while let Ok(ctl) = ctl_rx.recv() {
                match ctl {
                    HotkeyCtl::Update { bindings, ptt_key } => {
                        controller.update_bindings(bindings, ptt_key);
                    }
                }
            }
        })
        .expect("spawn hotkey thread");

    (ctl_tx, slot)
}

impl AppCore {
    fn start() -> Self {
        let paths = AppPaths::resolve();
        let config = paths.load_config();

        let media = Arc::new(MediaLibrary::new(
            paths.sounds_dir.clone(),
            paths.stickers_dir.clone(),
            paths.cache_dir.clone(),
            paths.media_dir.clone(),
        ));

        let overlay = OverlayShared::new(OverlaySettings {
            enabled: config.overlay_enabled,
            corner: config.overlay_corner,
            size: config.overlay_size,
            margin: config.overlay_margin,
            duration_ms: config.overlay_duration_ms,
        });
        start_overlay_backend(Arc::clone(&overlay));

        let (audio_out_tx, audio_out_rx) =
            crossbeam_channel::bounded::<crate::audio::OutboundAudio>(64);
        let audio_net_tx = audio_out_tx.clone();
        let (audio, audio_ctl, audio_status) = spawn_audio(
            AudioSettings {
                vad_threshold: config.vad_threshold,
                push_to_talk: config.push_to_talk,
                mic_gain: config.mic_gain,
                master_voice_volume: config.master_voice_volume,
                local_soundboard_volume: config.local_soundboard_volume,
                remote_soundboard_volume: config.remote_soundboard_volume,
                screen_volume: config.screen_audio_volume,
                music_volume: config.music_volume,
            },
            config.input_device.clone(),
            config.output_device.clone(),
            audio_out_tx,
        );

        let (sticker_tx, sticker_rx) = crossbeam_channel::unbounded::<ReceivedStickerEvent>();
        let (chat_tx, chat_rx) = crossbeam_channel::unbounded::<ReceivedChatEvent>();
        let (media_tx, media_rx) = crossbeam_channel::unbounded::<ReceivedMediaEvent>();
        let (screen_frame_tx, screen_frame_rx) =
            crossbeam_channel::bounded::<ReceivedScreenFrame>(4);
        let (music_ev_tx, music_ev_rx) = crossbeam_channel::unbounded::<ReceivedMusicEvent>();
        let (screen_status_tx, screen_status_rx) = crossbeam_channel::unbounded::<String>();
        let (screen_sources_tx, screen_sources_rx) =
            crossbeam_channel::unbounded::<Vec<CaptureSourceInfo>>();
        let (music_search_tx, music_search_rx) =
            crossbeam_channel::unbounded::<Result<Vec<YtSearchResult>, String>>();
        let (music_download_tx, music_download_rx) =
            crossbeam_channel::unbounded::<MusicDownloadDone>();
        let (music_progress_tx, music_progress_rx) =
            crossbeam_channel::unbounded::<MusicProgressEvent>();
        let frame_store = new_frame_store();
        spawn_screen_decoder(screen_frame_rx, Arc::clone(&frame_store));

        let initial_peers: Vec<String> = if config.auto_join_group {
            config
                .groups
                .get(config.selected_group)
                .map(|g| g.members.iter().map(|m| m.addr.clone()).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let auto_sync = AutoSync::new(config.auto_sync_stickers, config.auto_sync_sounds);

        let net = crate::net::start_network(
            config.listen_port,
            config.display_name.clone(),
            initial_peers,
            Arc::clone(&audio),
            Arc::clone(&media),
            audio_out_rx,
            sticker_tx,
            chat_tx,
            media_tx,
            screen_frame_tx,
            music_ev_tx,
            Arc::clone(&auto_sync),
        );

        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AppCommand>();
        if let Some(err) = crate::ipc::start_ipc_server(config.ipc_port, cmd_tx.clone()) {
            eprintln!("{err}");
        }
        let (hotkey_ctl, hotkey_status) = spawn_hotkeys(
            config.hotkeys.clone(),
            config.ptt_key.clone(),
            cmd_tx,
            Arc::clone(&audio),
        );

        let (ui_tx, ui_rx) = crossbeam_channel::unbounded::<UiEvent>();

        Self::new(
            paths,
            config,
            audio,
            audio_ctl,
            audio_status,
            net,
            media,
            overlay,
            auto_sync,
            hotkey_ctl,
            hotkey_status,
            cmd_rx,
            sticker_rx,
            chat_rx,
            media_rx,
            ui_rx,
            ui_tx,
            audio_net_tx,
            frame_store,
            screen_status_tx,
            screen_status_rx,
            screen_sources_tx,
            screen_sources_rx,
            music_ev_rx,
            music_search_tx,
            music_search_rx,
            music_download_tx,
            music_download_rx,
            music_progress_tx,
            music_progress_rx,
        )
    }
}

pub struct CoreHandle(pub Arc<Mutex<AppCore>>);

fn spawn_tick(app: AppHandle, core: Arc<Mutex<AppCore>>) {
    std::thread::Builder::new()
        .name("tailvoice-ui-tick".into())
        .spawn(move || {
            let mut last_chat_revision = u64::MAX;
            loop {
                std::thread::sleep(Duration::from_millis(TICK_MS));
                let snapshot = {
                    let mut guard = match core.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    guard.process_events();
                    guard.flush_config(false);
                    let include = guard.chat_revision != last_chat_revision;
                    last_chat_revision = guard.chat_revision;
                    guard.snapshot(include)
                };
                let _ = app.emit(STATE_EVENT, snapshot);
            }
        })
        .expect("spawn ui tick thread");
}

#[tauri::command]
pub fn tv_overlay(state: State<'_, CoreHandle>) -> crate::overlay::OverlayView {
    let guard = state.0.lock().unwrap();
    guard.overlay.view()
}

#[tauri::command]
pub fn tv_snapshot(state: State<'_, CoreHandle>) -> Snapshot {
    let mut guard = state.0.lock().unwrap();
    guard.process_events();
    guard.snapshot(true)
}

#[tauri::command]
pub fn tv_cmd(state: State<'_, CoreHandle>, name: String, args: Value) -> Result<(), String> {
    let mut guard = state.0.lock().unwrap();
    guard.process_events();
    match guard.dispatch(&name, args) {
        Ok(()) => {
            if name == "quit" {
                guard.flush_config(true);
            }
            Ok(())
        }
        Err(err) => {
            guard.notify(err);
            Err("command failed".to_string())
        }
    }
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn build_tray(app: &AppHandle) -> bool {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    let open = match MenuItem::with_id(app, "tray_open", "Open TailVoice", true, None::<&str>) {
        Ok(i) => i,
        Err(_) => return false,
    };
    let quit = match MenuItem::with_id(app, "tray_quit", "Quit TailVoice", true, None::<&str>) {
        Ok(i) => i,
        Err(_) => return false,
    };
    let menu = match Menu::with_items(app, &[&open, &quit]) {
        Ok(m) => m,
        Err(_) => return false,
    };
    let mut builder = TrayIconBuilder::with_id("tailvoice-tray")
        .menu(&menu)
        .tooltip("TailVoice — running in background")
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray_open" => show_main_window(app),
            "tray_quit" => {
                FORCE_QUIT.store(true, Ordering::Relaxed);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    match builder.build(app) {
        Ok(_) => true,
        Err(e) => {
            eprintln!("tray icon unavailable: {e}");
            false
        }
    }
}

#[tauri::command]
pub fn tv_quit(state: State<'_, CoreHandle>, app: AppHandle) {
    FORCE_QUIT.store(true, Ordering::Relaxed);
    if let Ok(mut guard) = state.0.lock() {
        let _ = guard.audio_ctl.send(AudioCtl::Shutdown);
        guard.flush_config(true);
    }
    app.exit(0);
}

pub fn run() {
    let core = Arc::new(Mutex::new(AppCore::start()));
    let tick_core = Arc::clone(&core);

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(CoreHandle(core))
        .invoke_handler(tauri::generate_handler![tv_snapshot, tv_cmd, tv_overlay, tv_quit])
        .setup(move |app| {
            TRAY_OK.store(build_tray(app.handle()), Ordering::Relaxed);
            spawn_tick(app.handle().clone(), Arc::clone(&tick_core));
            // Windows overlay: a fullscreen, transparent, click-through,
            // always-on-top webview (ui/overlay.html) that polls tv_overlay.
            // Linux/Wayland uses the native backend in overlay::wayland, so
            // that path stays single-implemented. Note: exclusive-fullscreen
            // games draw over every topmost window; borderless/windowed
            // fullscreen (the norm for streamers) shows the overlay fine.
            #[cfg(windows)]
            {
                use tauri::{WebviewUrl, WebviewWindowBuilder};
                let builder = WebviewWindowBuilder::new(
                    app,
                    "overlay",
                    WebviewUrl::App("overlay.html".into()),
                )
                .title("TailVoice Overlay")
                .transparent(true)
                .decorations(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .focusable(false)
                .shadow(false)
                .resizable(false)
                .visible(true);
                let builder = match app.primary_monitor() {
                    Ok(Some(monitor)) => {
                        let size = monitor.size();
                        builder.inner_size(size.width as f64, size.height as f64).position(0.0, 0.0)
                    }
                    _ => builder.inner_size(800.0, 600.0),
                };
                match builder.build() {
                    Ok(window) => {
                        let _ = window.set_ignore_cursor_events(true);
                    }
                    Err(err) => eprintln!("overlay window failed to build: {err}"),
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // The overlay window is a permanent layer, not a closable UI:
            // never quit to tray / exit because of it.
            if window.label() != "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
                return;
            }
            match event {
                WindowEvent::Focused(true) => {
                    if let Some(core) = window.app_handle().try_state::<CoreHandle>() {
                        if let Ok(mut guard) = core.0.lock() {
                            guard.window_visible = true;
                        }
                    }
                }
                WindowEvent::CloseRequested { api, .. } => {
                    let app = window.app_handle();
                    // Close-to-tray: hide the window and keep running in the
                    // background (voice, music and screen shares stay live)
                    // unless the user explicitly quit or disabled it. Without
                    // a working tray icon there is no way back in, so fall
                    // through to a real exit.
                    let close_to_tray = !FORCE_QUIT.load(Ordering::Relaxed)
                        && TRAY_OK.load(Ordering::Relaxed)
                        && app.try_state::<CoreHandle>().is_some_and(|core| {
                            core.0.lock()
                                .map(|mut guard| {
                                    guard.window_visible = false;
                                    guard.flush_config(true);
                                    guard.config.close_to_tray
                                })
                                .unwrap_or(false)
                        });
                    if close_to_tray {
                        api.prevent_close();
                        let _ = window.hide();
                        return;
                    }
                    // Persist immediately and stop audio before exiting.
                    // Relying on Drop for cpal/WASAPI streams can keep the
                    // process alive on Windows, so exit explicitly.
                    api.prevent_close();
                    if let Some(core) = app.try_state::<CoreHandle>() {
                        if let Ok(mut guard) = core.0.lock() {
                            let _ = guard.audio_ctl.send(AudioCtl::Shutdown);
                            guard.flush_config(true);
                        }
                    }
                    app.exit(0);
                }
                _ => {}
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running TailVoice");
}
