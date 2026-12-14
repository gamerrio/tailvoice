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
use crate::net::{
    AutoSync, NetCommand, NetworkHandle, PeerInfo, ReceivedChatEvent, ReceivedMediaEvent,
    ReceivedStickerEvent,
};
use crate::music::{MusicQueue, MusicTrack};
use crate::overlay::{start_overlay_backend, OverlaySettings, OverlayShared};
use crate::protocol::FileKind;
use crossbeam_channel::{Receiver, Sender};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};

pub const TICK_MS: u64 = 120;
pub const STATE_EVENT: &str = "tailvoice-state";
const SYSTEM_DEFAULT: &str = "System default";
const TOAST_TTL: Duration = Duration::from_secs(4);
const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(600);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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

#[derive(Clone, Debug)]
enum UiEvent {
    Picked { kind: FileKind, path: PathBuf },
    MusicPicked { path: PathBuf },
    Notice { message: String },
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
    music_queue: MusicQueue,
    input_devices: Vec<String>,
    output_devices: Vec<String>,
    toast: Option<(String, Instant)>,
    quick_bar_open: bool,
    config_dirty: bool,
    last_config_save: Instant,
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
pub struct MusicTrackView {
    pub name: String,
    pub label: String,
    pub path: String,
}

#[derive(Serialize, Clone)]
pub struct MusicView {
    pub current: Option<MusicTrackView>,
    pub queue: Vec<MusicTrackView>,
    pub volume: f32,
    pub playing: bool,
}

#[derive(Serialize, Clone)]
pub struct Snapshot {
    pub config: AppConfig,
    pub active_group: usize,
    pub peers: Vec<PeerView>,
    pub roster: Vec<RosterView>,
    pub sounds: Vec<ItemView>,
    pub stickers: Vec<ItemView>,
    pub music: MusicView,
    pub devices: DevicesView,
    pub paths: PathsView,
    pub status: StatusView,
    pub chat_revision: u64,
    pub chats: Option<Vec<ChatEntry>>,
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
            music_queue: MusicQueue::new(),
            input_devices,
            output_devices,
            toast: None,
            quick_bar_open: false,
            config_dirty: false,
            last_config_save: Instant::now(),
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
            music_volume: self.config.music_volume.clamp(0.0, 2.0),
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

    // ----- music queue ----------------------------------------------------
    // Progressive streaming would need a new wire protocol + seekable decode;
    // instead a track is decoded whole (like a soundboard clip, cached by
    // `load_sound_pcm`) and queued here. Peers hear it via the soundboard
    // pacer (`AudioKind::Soundboard`).

    fn resolve_music_track(&self, name: Option<String>, path: Option<String>) -> Result<MusicTrack, String> {
        if let Some(path) = path.as_deref().filter(|p| !p.trim().is_empty()) {
            let p = PathBuf::from(path);
            if p.is_file() {
                let label = name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| {
                    p.file_stem().and_then(|s| s.to_str()).unwrap_or("track").to_string()
                });
                return Ok(MusicTrack::new(label, p));
            }
        }
        let query = name.or(path).unwrap_or_default();
        let query = query.trim().to_string();
        if query.is_empty() {
            return Err("Choose a track to play".into());
        }
        match self.media.find_sound(&query) {
            Some(entry) => Ok(MusicTrack::new(entry.name, entry.path)),
            None => Err(format!("Music not found: {query}")),
        }
    }

    fn start_music_track(&mut self, track: MusicTrack) -> Result<(), String> {
        match self.media.load_sound_pcm(&track.path) {
            Ok(pcm) => {
                self.audio.music_play(pcm);
                let label = track.label();
                self.music_queue.play_now(track);
                self.notify(format!("Playing music: {label}"));
                Ok(())
            }
            Err(err) => Err(format!("Could not play {}: {err}", track.name)),
        }
    }

    /// Promote the next queued track; skips tracks that fail to decode.
    fn play_next_music(&mut self) -> bool {
        loop {
            let Some(track) = self.music_queue.advance().cloned() else {
                return false;
            };
            match self.start_music_track(track) {
                Ok(()) => return true,
                Err(err) => self.notify(err),
            }
        }
    }

    fn music_play(&mut self, track: MusicTrack) -> Result<(), String> {
        if self.music_queue.current().is_none() && !self.audio.music_is_active() {
            match self.start_music_track(track.clone()) {
                Ok(()) => Ok(()),
                Err(err) => {
                    // Fall back to queueing so a later download/retry can play it.
                    self.music_queue.enqueue(track);
                    Err(err)
                }
            }
        } else {
            let idx = self.music_queue.enqueue(track);
            self.notify(format!("Queued music at position {}", idx + 1));
            Ok(())
        }
    }

    fn music_enqueue(&mut self, track: MusicTrack) -> Result<(), String> {
        let idx = self.music_queue.enqueue(track);
        if self.music_queue.current().is_none() {
            // Nothing playing: start the head of the queue right away.
            if self.play_next_music() {
                Ok(())
            } else {
                Err("Queued track could not be played".into())
            }
        } else {
            self.notify(format!("Queued music at position {}", idx + 1));
            Ok(())
        }
    }

    /// Auto-advance when the monitor + network pacer have both finished.
    fn advance_music_if_finished(&mut self) {
        if self.music_queue.current().is_some() && !self.audio.music_is_active() {
            if !self.play_next_music() {
                self.notify("Music queue finished");
            }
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
                    // A download can unblock a queued track that was waiting
                    // for this file: start the queue if nothing is playing.
                    if self.music_queue.current().is_none()
                        && !self.music_queue.is_empty()
                    {
                        self.play_next_music();
                    }
                }
            }
        }

        while let Ok(event) = self.ui_rx.try_recv() {
            match event {
                UiEvent::Picked { kind, path } => self.handle_picked(kind, path),
                UiEvent::Notice { message } => self.notify(message),
                UiEvent::MusicPicked { path } => {
                    let label = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("track")
                        .to_string();
                    let track = MusicTrack::new(label, path);
                    if let Err(err) = self.music_enqueue(track) {
                        self.notify(err);
                    }
                }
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

        self.advance_music_if_finished();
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

    fn spawn_music_picker(&self) {
        let tx = self.ui_tx.clone();
        std::thread::Builder::new()
            .name("tailvoice-music-dialog".into())
            .spawn(move || {
                let dialog = rfd::FileDialog::new()
                    .set_title("Add music to queue")
                    .add_filter(
                        "Audio",
                        &["wav", "mp3", "ogg", "flac", "m4a", "aac", "opus"],
                    );
                if let Some(paths) = dialog.pick_files() {
                    for path in paths {
                        let _ = tx.send(UiEvent::MusicPicked { path });
                    }
                }
            })
            .ok();
    }

    /// Let the user pick where to save a received file (native save dialog),
    /// then copy the already-downloaded file there.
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
        self.spawn_picker_titled(kind, multiple, "");
    }

    fn spawn_picker_titled(&self, kind: FileKind, multiple: bool, title: &str) {
        let title = title.to_string();
        let tx = self.ui_tx.clone();
        std::thread::Builder::new()
            .name("tailvoice-file-dialog".into())
            .spawn(move || {
                let dialog = rfd::FileDialog::new();
                let dialog = if title.is_empty() {
                    dialog
                } else {
                    dialog.set_title(title)
                };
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
        let peers = self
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

        let track_view = |t: &MusicTrack| MusicTrackView {
            name: t.name.clone(),
            label: t.label(),
            path: t.path.to_string_lossy().into_owned(),
        };
        let music = MusicView {
            current: self.music_queue.current().map(&track_view),
            queue: self.music_queue.queued().iter().map(|t| track_view(t)).collect(),
            volume: self.audio.music_volume(),
            playing: self.audio.music_is_active(),
        };

        Snapshot {
            config: self.config.clone(),
            active_group: self.active_group_idx(),
            peers,
            roster: self.roster(),
            sounds,
            stickers,
            music,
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
            "music_play" => {
                let track = self.resolve_music_track(
                    args.get("name").and_then(Value::as_str).map(ToString::to_string),
                    args.get("path").and_then(Value::as_str).map(ToString::to_string),
                )?;
                if let Err(err) = self.music_play(track) {
                    return Err(err);
                }
            }
            "music_enqueue" => {
                let track = self.resolve_music_track(
                    args.get("name").and_then(Value::as_str).map(ToString::to_string),
                    args.get("path").and_then(Value::as_str).map(ToString::to_string),
                )?;
                if let Err(err) = self.music_enqueue(track) {
                    return Err(err);
                }
            }
            "music_queue_remove" => {
                let idx = u("index")?;
                match self.music_queue.remove(idx) {
                    Some(track) => self.notify(format!("Removed {} from music queue", track.label())),
                    None => return Err("No queued track at that position".into()),
                }
            }
            "music_queue_clear" => {
                self.music_queue.clear_queue();
                self.notify("Cleared music queue");
            }
            "music_next" => {
                self.audio.music_stop();
                if !self.play_next_music() {
                    self.music_queue.stop();
                    self.notify("Music queue finished");
                }
            }
            "music_skip" => {
                self.audio.music_stop();
                if !self.play_next_music() {
                    self.music_queue.stop();
                    self.notify("Music queue finished");
                }
            }
            "music_stop" => {
                self.audio.music_stop();
                self.music_queue.stop();
                self.notify("Stopped music");
            }
            "music_set_volume" => {
                // Accept both { volume } (current UI) and legacy { value }.
                let volume = f("volume").or_else(|_| f("value"))?.clamp(0.0, 2.0);
                self.config.music_volume = volume;
                self.audio.music_set_volume(volume);
                self.mark_dirty();
            }
            "pick_files" => {
                let kind_str = s("kind")?;
                if kind_str.eq_ignore_ascii_case("music") {
                    self.spawn_music_picker();
                    return Ok(());
                }
                let kind = file_kind_from_str(&kind_str).ok_or("unknown file kind")?;
                let multiple = args
                    .get("multiple")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                self.spawn_picker(kind, multiple);
            }
            "pick_music" => {
                self.spawn_music_picker();
            }
            "pick_host_file" => {
                // "Host file": pick any file and share it to connected peers
                // via the same ChatMedia transfer path as share_media.
                self.spawn_picker_titled(
                    FileKind::ChatMedia,
                    true,
                    "Host file — send to connected peers",
                );
            }
            "import_paths" => {
                let kind_str = s("kind")?;
                if kind_str.eq_ignore_ascii_case("music") {
                    if let Some(paths) = args.get("paths").and_then(Value::as_array) {
                        for path in paths.iter().filter_map(Value::as_str) {
                            let p = PathBuf::from(path);
                            let label = p
                                .file_stem()
                                .and_then(|stem| stem.to_str())
                                .unwrap_or("track")
                                .to_string();
                            if let Err(err) = self.music_enqueue(MusicTrack::new(label, p)) {
                                self.notify(err);
                            }
                        }
                    }
                    return Ok(());
                }
                let kind = file_kind_from_str(&kind_str).ok_or("unknown file kind")?;
                if let Some(paths) = args.get("paths").and_then(Value::as_array) {
                    for path in paths.iter().filter_map(Value::as_str) {
                        self.handle_picked(kind, PathBuf::from(path));
                    }
                }
            }
            "host_file" => {
                // Host a file for connected peers (alias of share_media).
                if let Some(paths) = args.get("paths").and_then(Value::as_array) {
                    for path in paths.iter().filter_map(Value::as_str) {
                        self.share_media_path(PathBuf::from(path));
                    }
                } else if let Ok(path) = s("path") {
                    self.share_media_path(PathBuf::from(path));
                }
            }
            "save_media_file" => {
                let path = PathBuf::from(s("path")?);
                if !path.is_file() {
                    return Err("That file has not finished downloading yet".into());
                }
                self.spawn_save_file_dialog(path);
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
                    "music_volume" => {
                        self.config.music_volume = value.clamp(0.0, 2.0);
                        self.audio.music_set_volume(value);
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
            "quit" => {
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
        let (audio, audio_ctl, audio_status) = spawn_audio(
            AudioSettings {
                vad_threshold: config.vad_threshold,
                push_to_talk: config.push_to_talk,
                mic_gain: config.mic_gain,
                master_voice_volume: config.master_voice_volume,
                local_soundboard_volume: config.local_soundboard_volume,
                remote_soundboard_volume: config.remote_soundboard_volume,
                music_volume: config.music_volume.clamp(0.0, 2.0),
            },
            config.input_device.clone(),
            config.output_device.clone(),
            audio_out_tx,
        );

        let (sticker_tx, sticker_rx) = crossbeam_channel::unbounded::<ReceivedStickerEvent>();
        let (chat_tx, chat_rx) = crossbeam_channel::unbounded::<ReceivedChatEvent>();
        let (media_tx, media_rx) = crossbeam_channel::unbounded::<ReceivedMediaEvent>();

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

#[tauri::command]
pub fn tv_quit(state: State<'_, CoreHandle>, app: AppHandle) {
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
        .invoke_handler(tauri::generate_handler![tv_snapshot, tv_cmd, tv_quit])
        .setup(move |app| {
            spawn_tick(app.handle().clone(), Arc::clone(&tick_core));
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                // Persist immediately and stop audio before exiting. Relying on
                // Drop for cpal/WASAPI streams can keep the process alive on
                // Windows, so exit explicitly.
                api.prevent_close();
                let app = window.app_handle();
                if let Some(core) = app.try_state::<CoreHandle>() {
                    if let Ok(mut guard) = core.0.lock() {
                        let _ = guard.audio_ctl.send(AudioCtl::Shutdown);
                        guard.flush_config(true);
                    }
                }
                app.exit(0);
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running TailVoice");
}
