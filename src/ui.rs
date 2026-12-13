use crate::audio::{list_input_devices, list_output_devices, AudioEngine, AudioSettings};
use crate::chat_store::{ChatBody, ChatEntry, ChatStore};
use crate::config::{
    make_badge, AppConfig, AppPaths, HotkeyAction, HotkeyBinding, OverlayCorner, PeerGroup,
    SavedPeer, ThemeChoice,
};
use crate::ipc::{AppCommand, HotkeyController};
use crate::media::{MediaLibrary, SoundEntry, StickerEntry};
use crate::net::{
    AutoSync, NetCommand, NetworkHandle, PeerInfo, ReceivedChatEvent, ReceivedMediaEvent,
    ReceivedStickerEvent,
};
use crate::overlay::{OverlaySettings, OverlayShared};
use crate::protocol::FileKind;
use crossbeam_channel::{Receiver, Sender};
use iced::border::{self, Border};
use iced::font::{Font, Weight};
use iced::widget::{
    button, column, container, image, row, scrollable, slider, space, svg, text, text_input,
    toggler,
};
use iced::widget::{
    button::Status as ButtonStatus, container::Style as ContainerStyle, text::Style as TextStyle,
};
use iced::{
    Alignment, Color, ContentFit, Element, Length, Padding, Shadow, Subscription, Task, Theme,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CHAT_SCROLL_ID: &str = "tailvoice-chat-scroll";
const RAIL_WIDTH: f32 = 76.0;
const SIDEBAR_WIDTH: f32 = 248.0;
const TICK_MS: u64 = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Chat,
    Soundboard,
    Stickers,
    Settings,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Tab::Chat => "Chat",
            Tab::Soundboard => "Soundboard",
            Tab::Stickers => "Stickers",
            Tab::Settings => "Settings",
        }
    }

    fn channel(self) -> &'static str {
        match self {
            Tab::Chat => "general",
            Tab::Soundboard => "soundboard",
            Tab::Stickers => "stickers",
            Tab::Settings => "settings",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Tab::Chat => Icon::Chat,
            Tab::Soundboard => Icon::Soundboard,
            Tab::Stickers => Icon::Stickers,
            Tab::Settings => Icon::Settings,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Icon {
    Chat,
    Soundboard,
    Stickers,
    Settings,
    Plus,
    Close,
    Mic,
    MicOff,
    Headphones,
    HeadphonesOff,
    Send,
    Image,
    File,
    Users,
    Trash,
    Play,
    Stop,
    Bolt,
    Folder,
    Search,
}

impl Icon {
    fn bytes(self) -> &'static [u8] {
        match self {
            Icon::Chat => include_bytes!("../assets/icons/chat.svg"),
            Icon::Soundboard => include_bytes!("../assets/icons/soundboard.svg"),
            Icon::Stickers => include_bytes!("../assets/icons/sticker.svg"),
            Icon::Settings => include_bytes!("../assets/icons/settings.svg"),
            Icon::Plus => include_bytes!("../assets/icons/plus.svg"),
            Icon::Close => include_bytes!("../assets/icons/close.svg"),
            Icon::Mic => include_bytes!("../assets/icons/mic.svg"),
            Icon::MicOff => include_bytes!("../assets/icons/mic-off.svg"),
            Icon::Headphones => include_bytes!("../assets/icons/headphones.svg"),
            Icon::HeadphonesOff => include_bytes!("../assets/icons/headphones-off.svg"),
            Icon::Send => include_bytes!("../assets/icons/send.svg"),
            Icon::Image => include_bytes!("../assets/icons/image.svg"),
            Icon::File => include_bytes!("../assets/icons/file.svg"),
            Icon::Users => include_bytes!("../assets/icons/users.svg"),
            Icon::Trash => include_bytes!("../assets/icons/trash.svg"),
            Icon::Play => include_bytes!("../assets/icons/play.svg"),
            Icon::Stop => include_bytes!("../assets/icons/stop.svg"),
            Icon::Bolt => include_bytes!("../assets/icons/bolt.svg"),
            Icon::Folder => include_bytes!("../assets/icons/folder.svg"),
            Icon::Search => include_bytes!("../assets/icons/search.svg"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IconTint {
    Base,
    Muted,
    Primary,
    White,
    Danger,
}

fn icon_tint(theme: &Theme, tint: IconTint) -> Color {
    let extended = theme.extended_palette();
    match tint {
        IconTint::Base => extended.background.base.text,
        IconTint::Muted => Color {
            a: 0.62,
            ..extended.background.base.text
        },
        IconTint::Primary => extended.primary.base.color,
        IconTint::White => Color::WHITE,
        IconTint::Danger => extended.danger.base.color,
    }
}

fn icon<'a>(kind: Icon, size: f32, tint: IconTint) -> Element<'a, Message> {
    svg::Svg::new(svg::Handle::from_memory(kind.bytes()))
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .content_fit(ContentFit::Contain)
        .style(move |theme, _| svg::Style {
            color: Some(icon_tint(theme, tint)),
        })
        .into()
}

fn icon_label<'a>(
    kind: Icon,
    label: impl ToString,
    icon_size: f32,
    text_size: f32,
    tint: IconTint,
) -> Element<'a, Message> {
    row![
        icon(kind, icon_size, tint),
        text(label.to_string()).size(text_size)
    ]
    .spacing(7)
    .align_y(Alignment::Center)
    .into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewHotkeyKind {
    SendSticker,
    PlaySound,
    StopSounds,
    ToggleMute,
    ToggleDeafen,
    ToggleQuickBar,
}

impl NewHotkeyKind {
    const ALL: [NewHotkeyKind; 6] = [
        NewHotkeyKind::SendSticker,
        NewHotkeyKind::PlaySound,
        NewHotkeyKind::ToggleQuickBar,
        NewHotkeyKind::ToggleMute,
        NewHotkeyKind::ToggleDeafen,
        NewHotkeyKind::StopSounds,
    ];

    fn label(self) -> &'static str {
        match self {
            NewHotkeyKind::SendSticker => "Send Sticker",
            NewHotkeyKind::PlaySound => "Play Sound",
            NewHotkeyKind::StopSounds => "Stop Sounds",
            NewHotkeyKind::ToggleMute => "Toggle Mute",
            NewHotkeyKind::ToggleDeafen => "Toggle Deafen",
            NewHotkeyKind::ToggleQuickBar => "Toggle Quick Bar",
        }
    }

    fn needs_arg(self) -> bool {
        matches!(self, NewHotkeyKind::SendSticker | NewHotkeyKind::PlaySound)
    }
}

impl std::fmt::Display for NewHotkeyKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Clone, Debug)]
enum UiEvent {
    Picked { kind: FileKind, path: PathBuf },
}

#[derive(Clone, Debug)]
pub enum Message {
    Tick,
    WindowOpened(iced::window::Id),
    SelectTab(Tab),
    SelectGroup(usize),
    ToggleAddGroup,
    NewGroupNameChanged(String),
    AddGroup,
    RemoveGroup(usize),
    MemberNameChanged(String),
    MemberAddrChanged(String),
    AddMember,
    RemoveMember(usize, usize),
    AutoJoinToggled(bool),
    ConnectMember(String),
    DisconnectPeer(SocketAddr),
    TogglePeerMute(SocketAddr),
    PeerVolumeChanged(SocketAddr, f32),
    ChatInputChanged(String),
    SubmitChat,
    ToggleStickerDrawer,
    PickMedia,
    PickSound,
    PickSticker,
    PlaySound(String),
    SendSticker(String),
    StopSounds,
    DeleteMedia(PathBuf),
    OpenPath(PathBuf),
    ToggleMute,
    ToggleDeafen,
    ToggleQuickBar,
    QuickQueryChanged(String),
    QuickSubmit,
    ThemeSelected(ThemeChoice),
    DisplayNameChanged(String),
    ApplyDisplayName,
    InputDeviceSelected(String),
    OutputDeviceSelected(String),
    RefreshDevices,
    VADThreshold(f32),
    MicGain(f32),
    MasterVolume(f32),
    LocalSoundboardVolume(f32),
    RemoteSoundboardVolume(f32),
    PushToTalkToggled(bool),
    PttKeyChanged(String),
    ToggleOverlay(bool),
    OverlayCornerSelected(OverlayCorner),
    OverlaySize(f32),
    OverlayDuration(f32),
    OverlayMargin(f32),
    ToggleAutoSyncStickers(bool),
    ToggleAutoSyncSounds(bool),
    BroadcastInventory,
    NewHotkeyKindSelected(NewHotkeyKind),
    NewHotkeyComboChanged(String),
    NewHotkeyArgChanged(String),
    AddHotkey,
    RemoveHotkey(usize),
    SoundSearchChanged(String),
    StickerSearchChanged(String),
    ClearToast,
}

struct RosterUser {
    name: String,
    addr: Option<SocketAddr>,
    connected: bool,
    speaking: bool,
    muted: bool,
}

pub struct TailVoiceApp {
    paths: AppPaths,
    config: AppConfig,
    audio: AudioEngine,
    net: NetworkHandle,
    media: Arc<MediaLibrary>,
    overlay: Arc<OverlayShared>,
    hotkey_ctrl: HotkeyController,
    cmd_rx: Receiver<AppCommand>,
    sticker_rx: Receiver<ReceivedStickerEvent>,
    chat_rx: Receiver<ReceivedChatEvent>,
    media_rx: Receiver<ReceivedMediaEvent>,
    auto_sync: Arc<AutoSync>,
    chat_store: ChatStore,

    ui_tx: Sender<UiEvent>,
    ui_rx: Receiver<UiEvent>,

    tab: Tab,
    peer_mutes: HashMap<SocketAddr, bool>,
    peer_volumes: HashMap<SocketAddr, f32>,
    quick_bar_open: bool,
    quick_query: String,
    sticker_drawer_open: bool,
    chat_input: String,
    chats: Vec<ChatEntry>,
    next_chat_id: u64,
    chat_unread: usize,
    scroll_chat_pending: bool,
    toast: Option<(String, Instant)>,

    sounds: Vec<SoundEntry>,
    stickers: Vec<StickerEntry>,
    sound_search: String,
    sticker_search: String,

    input_devices: Vec<String>,
    output_devices: Vec<String>,

    add_group_open: bool,
    new_group_name: String,
    member_name: String,
    member_addr: String,

    new_hk_combo: String,
    new_hk_kind: NewHotkeyKind,
    new_hk_arg: String,

    image_cache: Mutex<HashMap<PathBuf, image::Handle>>,
    sticker_cache: Mutex<HashMap<PathBuf, image::Handle>>,
    hash_sticker_cache: Mutex<HashMap<String, image::Handle>>,
    window_id: Option<iced::window::Id>,
    focus_pending: bool,
}

#[allow(clippy::too_many_arguments)]
impl TailVoiceApp {
    pub fn new(
        paths: AppPaths,
        config: AppConfig,
        audio: AudioEngine,
        net: NetworkHandle,
        media: Arc<MediaLibrary>,
        overlay: Arc<OverlayShared>,
        hotkey_ctrl: HotkeyController,
        cmd_rx: Receiver<AppCommand>,
        sticker_rx: Receiver<ReceivedStickerEvent>,
        chat_rx: Receiver<ReceivedChatEvent>,
        media_rx: Receiver<ReceivedMediaEvent>,
        auto_sync: Arc<AutoSync>,
    ) -> Self {
        let (ui_tx, ui_rx) = crossbeam_channel::unbounded();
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

        Self {
            paths,
            config,
            audio,
            net,
            media,
            overlay,
            hotkey_ctrl,
            cmd_rx,
            sticker_rx,
            chat_rx,
            media_rx,
            auto_sync,
            chat_store,
            ui_tx,
            ui_rx,
            tab: Tab::Chat,
            peer_mutes: HashMap::new(),
            peer_volumes: HashMap::new(),
            quick_bar_open: false,
            quick_query: String::new(),
            sticker_drawer_open: false,
            chat_input: String::new(),
            chats,
            next_chat_id,
            chat_unread: 0,
            scroll_chat_pending: true,
            toast: None,
            sounds,
            stickers,
            sound_search: String::new(),
            sticker_search: String::new(),
            input_devices: list_input_devices(),
            output_devices: list_output_devices(),
            add_group_open: false,
            new_group_name: String::new(),
            member_name: String::new(),
            member_addr: String::new(),
            new_hk_combo: "Alt+1".into(),
            new_hk_kind: NewHotkeyKind::SendSticker,
            new_hk_arg: String::new(),
            image_cache: Mutex::new(HashMap::new()),
            sticker_cache: Mutex::new(HashMap::new()),
            hash_sticker_cache: Mutex::new(HashMap::new()),
            window_id: None,
            focus_pending: false,
        }
    }

    fn active_group_idx(&self) -> usize {
        self.config
            .selected_group
            .min(self.config.groups.len().saturating_sub(1))
    }

    fn active_group(&self) -> Option<&PeerGroup> {
        self.config.groups.get(self.active_group_idx())
    }

    fn save_config(&self) {
        let _ = self.paths.save_config(&self.config);
    }

    fn notify(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
    }

    fn sync_audio_settings(&self) {
        let mut settings = self.audio.shared.settings.lock().unwrap();
        *settings = AudioSettings {
            vad_threshold: self.config.vad_threshold,
            push_to_talk: self.config.push_to_talk,
            mic_gain: self.config.mic_gain,
            master_voice_volume: self.config.master_voice_volume,
            local_soundboard_volume: self.config.local_soundboard_volume,
            remote_soundboard_volume: self.config.remote_soundboard_volume,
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
        self.chat_unread = 0;
        self.scroll_chat_pending = true;
        if self.config.auto_join_group {
            let _ = self.net.cmd_tx.send(NetCommand::SwitchGroupPeers(addrs));
            self.notify(format!("Joined {name}"));
        } else {
            let _ = self.net.cmd_tx.send(NetCommand::DisconnectAll);
            self.notify(format!("Selected {name} (not connecting)"));
        }
        self.save_config();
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
        if let Some(group) = self.active_group() {
            let _ = self.chat_store.append(&group.name, &entry);
        }
        self.scroll_chat_pending = true;
        if self.tab != Tab::Chat {
            self.chat_unread += 1;
        }
    }

    fn send_chat(&mut self) {
        let text_value = self.chat_input.trim().to_string();
        if text_value.is_empty() {
            return;
        }
        self.chat_input.clear();
        let _ = self
            .net
            .cmd_tx
            .send(NetCommand::SendChat(text_value.clone()));
        let name = self.config.display_name.clone();
        self.append_chat(name, true, ChatBody::Text { text: text_value });
    }

    fn play_sound_entry(&mut self, entry: &SoundEntry) {
        match self.media.load_sound_pcm(&entry.path) {
            Ok(pcm) => {
                self.audio.shared.play_sound_clip(pcm);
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
                // Keep a copy in the cache so history can be restored after a restart.
                let _ = std::fs::write(
                    self.media.cache_path_for(&decoded.hash, &decoded.ext),
                    decoded.wire_bytes.as_slice(),
                );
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
                        path: self.media.cache_path_for(&decoded.hash, &decoded.ext),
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
        self.sticker_cache.lock().unwrap().clear();
        self.hash_sticker_cache.lock().unwrap().clear();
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
                self.audio.shared.stop_all_sounds();
                self.notify("Stopped all soundboard clips");
            }
            AppCommand::ToggleMute => {
                let prev = self.audio.shared.muted.load(Ordering::Relaxed);
                self.audio.shared.muted.store(!prev, Ordering::Relaxed);
            }
            AppCommand::ToggleDeafen => {
                let prev = self.audio.shared.deafened.load(Ordering::Relaxed);
                self.audio.shared.deafened.store(!prev, Ordering::Relaxed);
            }
            AppCommand::ToggleQuickBar => {
                self.quick_bar_open = !self.quick_bar_open;
                if self.quick_bar_open {
                    self.focus_pending = true;
                } else {
                    self.quick_query.clear();
                }
            }
        }
    }

    /// Drain all cross-thread channels. Returns true when new chat entries arrived.
    fn process_events(&mut self) -> bool {
        let mut chat_changed = false;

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
            chat_changed = true;
        }

        while let Ok(event) = self.chat_rx.try_recv() {
            self.append_chat(
                event.sender_name,
                false,
                ChatBody::Text { text: event.text },
            );
            chat_changed = true;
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
                    chat_changed = true;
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

        while let Ok(event) = self.ui_rx.try_recv() {
            match event {
                UiEvent::Picked { kind, path } => self.handle_picked(kind, path),
            }
        }

        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.handle_app_command(cmd);
        }

        chat_changed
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
                        ext: dest
                            .extension()
                            .and_then(|s| s.to_str())
                            .unwrap_or("png")
                            .to_ascii_lowercase(),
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
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("bin")
            .to_ascii_lowercase();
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
                    FileKind::Sticker => {
                        dialog.add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp", "bmp"])
                    }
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

    fn update_hotkeys(&mut self) {
        self.hotkey_ctrl
            .update_bindings(self.config.hotkeys.clone(), self.config.ptt_key.clone());
        self.save_config();
    }

    fn roster(&self) -> Vec<RosterUser> {
        let peers = self.peers();
        let mut used = vec![false; peers.len()];
        let mut out = Vec::new();

        if let Some(group) = self.active_group() {
            for member in &group.members {
                let parsed = member.addr.parse::<SocketAddr>().ok();
                let idx = peers.iter().position(|peer| {
                    peer.addr
                        == parsed.unwrap_or_else(|| {
                            "0.0.0.0:0".parse().expect("valid placeholder socket addr")
                        })
                        || peer.addr.to_string() == member.addr
                        || (!member.name.trim().is_empty()
                            && peer.name.eq_ignore_ascii_case(member.name.trim()))
                });
                if let Some(idx) = idx {
                    used[idx] = true;
                }
                let (name, addr, connected, speaking) = match idx {
                    Some(idx) => {
                        let peer = &peers[idx];
                        (
                            peer.name.clone(),
                            Some(peer.addr),
                            peer.connected,
                            peer.connected && self.audio.shared.is_peer_speaking(&peer.addr),
                        )
                    }
                    None => (member.name.clone(), parsed, false, false),
                };
                let muted = addr
                    .and_then(|addr| self.peer_mutes.get(&addr).copied())
                    .unwrap_or(false);
                out.push(RosterUser {
                    name,
                    addr,
                    connected,
                    speaking,
                    muted,
                });
            }
        }

        for (idx, peer) in peers.iter().enumerate() {
            if used[idx] {
                continue;
            }
            out.push(RosterUser {
                name: peer.name.clone(),
                addr: Some(peer.addr),
                connected: peer.connected,
                speaking: peer.connected && self.audio.shared.is_peer_speaking(&peer.addr),
                muted: self.peer_mutes.get(&peer.addr).copied().unwrap_or(false),
            });
        }
        out
    }

    fn peers(&self) -> Vec<PeerInfo> {
        self.net.peers_snapshot.lock().unwrap().clone()
    }

    fn sticker_handle(&self, entry: &StickerEntry) -> Option<image::Handle> {
        if let Some(handle) = self.sticker_cache.lock().unwrap().get(&entry.path) {
            return Some(handle.clone());
        }
        let decoded = self.media.load_sticker(entry).ok()?;
        let frame = decoded.frames.first()?;
        let handle = image::Handle::from_rgba(frame.width, frame.height, frame.rgba.clone());
        self.sticker_cache
            .lock()
            .unwrap()
            .insert(entry.path.clone(), handle.clone());
        Some(handle)
    }

    fn sticker_handle_for_hash(
        &self,
        hash_hex: &str,
        label: &str,
        path: Option<&Path>,
    ) -> Option<image::Handle> {
        if let Some(handle) = self.hash_sticker_cache.lock().unwrap().get(hash_hex) {
            return Some(handle.clone());
        }
        let hash = parse_hash(hash_hex)?;
        let handle = if let Some(decoded) = self.media.get_by_hash(&hash, label) {
            let frame = decoded.frames.first()?;
            image::Handle::from_rgba(frame.width, frame.height, frame.rgba.clone())
        } else {
            let path = path?;
            if path.exists() {
                image::Handle::from_path(path)
            } else {
                return None;
            }
        };
        self.hash_sticker_cache
            .lock()
            .unwrap()
            .insert(hash_hex.to_string(), handle.clone());
        Some(handle)
    }

    fn image_handle(&self, path: &Path) -> Option<image::Handle> {
        if let Some(handle) = self.image_cache.lock().unwrap().get(path) {
            return Some(handle.clone());
        }
        if !path.exists() {
            return None;
        }
        // Decode and shrink previews so a huge shared screenshot cannot eat
        // all the GPU memory. The full file is still opened from disk on click.
        let decoded = ::image::open(path).ok()?;
        let (width, height) = ::image::GenericImageView::dimensions(&decoded);
        const MAX_PREVIEW: u32 = 720;
        let preview = if width > MAX_PREVIEW || height > MAX_PREVIEW {
            decoded.resize(
                MAX_PREVIEW,
                MAX_PREVIEW,
                ::image::imageops::FilterType::Triangle,
            )
        } else {
            decoded
        };
        let rgba = preview.to_rgba8();
        let handle = image::Handle::from_rgba(rgba.width(), rgba.height(), rgba.into_raw());
        self.image_cache
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), handle.clone());
        Some(handle)
    }

    pub fn theme(&self) -> Theme {
        match self.config.theme {
            ThemeChoice::Discord => Theme::custom(
                "TailVoice Discord",
                iced::theme::Palette {
                    background: Color::from_rgb8(0x31, 0x33, 0x38),
                    text: Color::from_rgb8(0xF2, 0xF3, 0xF5),
                    primary: Color::from_rgb8(0x58, 0x65, 0xF2),
                    success: Color::from_rgb8(0x23, 0xA5, 0x5A),
                    warning: Color::from_rgb8(0xF0, 0xB2, 0x32),
                    danger: Color::from_rgb8(0xDA, 0x37, 0x3C),
                },
            ),
            ThemeChoice::Midnight => Theme::custom(
                "TailVoice Midnight",
                iced::theme::Palette {
                    background: Color::from_rgb8(0x11, 0x13, 0x1A),
                    text: Color::from_rgb8(0xE6, 0xE9, 0xF0),
                    primary: Color::from_rgb8(0x6C, 0x8C, 0xFF),
                    success: Color::from_rgb8(0x39, 0xD3, 0x9A),
                    warning: Color::from_rgb8(0xF5, 0xC5, 0x6B),
                    danger: Color::from_rgb8(0xFF, 0x6B, 0x81),
                },
            ),
            ThemeChoice::CatppuccinMocha => Theme::CatppuccinMocha,
            ThemeChoice::TokyoNight => Theme::TokyoNight,
            ThemeChoice::Nord => Theme::Nord,
            ThemeChoice::Dracula => Theme::Dracula,
            ThemeChoice::GruvboxDark => Theme::GruvboxDark,
            ThemeChoice::Oxocarbon => Theme::Oxocarbon,
            ThemeChoice::Light => Theme::Light,
        }
    }

    pub fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            iced::time::every(Duration::from_millis(TICK_MS)).map(|_| Message::Tick),
            iced::window::open_events().map(Message::WindowOpened),
        ])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WindowOpened(id) => {
                self.window_id = Some(id);
                Task::none()
            }
            Message::Tick => {
                let chat_changed = self.process_events();
                if let Some((_, shown)) = &self.toast {
                    if shown.elapsed() > Duration::from_secs(4) {
                        self.toast = None;
                    }
                }
                if chat_changed {
                    self.scroll_chat_pending = true;
                }
                let mut tasks = Vec::new();
                if self.scroll_chat_pending && self.tab == Tab::Chat {
                    self.scroll_chat_pending = false;
                    tasks.push(iced::widget::operation::snap_to_end(CHAT_SCROLL_ID));
                }
                if self.focus_pending {
                    self.focus_pending = false;
                    if let Some(id) = self.window_id {
                        tasks.push(iced::window::gain_focus(id));
                    }
                }
                Task::batch(tasks)
            }
            Message::SelectTab(tab) => {
                self.tab = tab;
                if tab == Tab::Chat {
                    self.chat_unread = 0;
                    self.scroll_chat_pending = true;
                    return iced::widget::operation::snap_to_end(CHAT_SCROLL_ID);
                }
                Task::none()
            }
            Message::SelectGroup(idx) => {
                self.select_group(idx);
                Task::none()
            }
            Message::ToggleAddGroup => {
                self.add_group_open = !self.add_group_open;
                Task::none()
            }
            Message::NewGroupNameChanged(value) => {
                self.new_group_name = value;
                Task::none()
            }
            Message::AddGroup => {
                let name = self.new_group_name.trim().to_string();
                if name.is_empty() {
                    self.notify("Give the squad a name first");
                } else {
                    self.config
                        .groups
                        .push(PeerGroup::new(name.clone(), Vec::new()));
                    self.new_group_name.clear();
                    self.add_group_open = false;
                    self.save_config();
                    self.notify(format!("Created squad {name}"));
                }
                Task::none()
            }
            Message::RemoveGroup(idx) => {
                if self.config.groups.len() > 1 && idx < self.config.groups.len() {
                    let removed = self.config.groups.remove(idx);
                    let next = if self.config.selected_group >= self.config.groups.len() {
                        self.config.groups.len() - 1
                    } else if self.config.selected_group > idx {
                        self.config.selected_group - 1
                    } else {
                        self.config.selected_group
                    };
                    self.config.selected_group = next;
                    self.select_group(next);
                    self.notify(format!("Removed squad {}", removed.name));
                }
                Task::none()
            }
            Message::MemberNameChanged(value) => {
                self.member_name = value;
                Task::none()
            }
            Message::MemberAddrChanged(value) => {
                self.member_addr = value;
                Task::none()
            }
            Message::AddMember => {
                let addr = self.member_addr.trim().to_string();
                if addr.is_empty() {
                    self.notify("Enter a Tailscale IP or hostname first");
                } else {
                    let name = self.member_name.trim().to_string();
                    let name = if name.is_empty() { addr.clone() } else { name };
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
                    self.member_name.clear();
                    self.member_addr.clear();
                    self.save_config();
                    self.notify(format!("Added {name} ({addr})"));
                }
                Task::none()
            }
            Message::RemoveMember(group_idx, member_idx) => {
                if let Some(group) = self.config.groups.get_mut(group_idx) {
                    if member_idx < group.members.len() {
                        let removed = group.members.remove(member_idx);
                        self.save_config();
                        self.notify(format!("Removed {}", removed.name));
                    }
                }
                Task::none()
            }
            Message::AutoJoinToggled(value) => {
                self.config.auto_join_group = value;
                self.save_config();
                Task::none()
            }
            Message::ConnectMember(addr) => {
                let _ = self.net.cmd_tx.send(NetCommand::ConnectPeer {
                    addr_str: addr.clone(),
                    manual: true,
                });
                self.notify(format!("Connecting to {addr}"));
                Task::none()
            }
            Message::DisconnectPeer(addr) => {
                let _ = self.net.cmd_tx.send(NetCommand::RemovePeer { addr });
                self.notify(format!("Disconnected {addr}"));
                Task::none()
            }
            Message::TogglePeerMute(addr) => {
                let next = !self.peer_mutes.get(&addr).copied().unwrap_or(false);
                self.peer_mutes.insert(addr, next);
                self.audio.shared.set_peer_muted(addr, next);
                self.audio.shared.set_peer_soundboard_muted(addr, next);
                Task::none()
            }
            Message::PeerVolumeChanged(addr, volume) => {
                let volume = volume.clamp(0.0, 2.0);
                self.peer_volumes.insert(addr, volume);
                self.audio.shared.set_peer_volume(addr, volume);
                Task::none()
            }
            Message::ChatInputChanged(value) => {
                self.chat_input = value;
                Task::none()
            }
            Message::SubmitChat => {
                self.send_chat();
                iced::widget::operation::snap_to_end(CHAT_SCROLL_ID)
            }
            Message::ToggleStickerDrawer => {
                self.sticker_drawer_open = !self.sticker_drawer_open;
                Task::none()
            }
            Message::PickMedia => {
                self.spawn_picker(FileKind::ChatMedia, true);
                Task::none()
            }
            Message::PickSound => {
                self.spawn_picker(FileKind::Sound, true);
                Task::none()
            }
            Message::PickSticker => {
                self.spawn_picker(FileKind::Sticker, true);
                Task::none()
            }
            Message::PlaySound(name) => {
                self.play_sound_query(&name);
                Task::none()
            }
            Message::SendSticker(name) => {
                self.send_sticker_query(&name);
                self.sticker_drawer_open = false;
                Task::none()
            }
            Message::StopSounds => {
                self.audio.shared.stop_all_sounds();
                self.notify("Stopped all soundboard clips");
                Task::none()
            }
            Message::DeleteMedia(path) => {
                match self.media.delete_file(&path) {
                    Ok(()) => {
                        self.refresh_media();
                        self.broadcast_inventory_if_enabled();
                        self.notify("Removed media file");
                    }
                    Err(err) => self.notify(err),
                }
                Task::none()
            }
            Message::OpenPath(path) => {
                let _ = open::that(path);
                Task::none()
            }
            Message::ToggleMute => {
                let prev = self.audio.shared.muted.load(Ordering::Relaxed);
                self.audio.shared.muted.store(!prev, Ordering::Relaxed);
                Task::none()
            }
            Message::ToggleDeafen => {
                let prev = self.audio.shared.deafened.load(Ordering::Relaxed);
                self.audio.shared.deafened.store(!prev, Ordering::Relaxed);
                Task::none()
            }
            Message::ToggleQuickBar => {
                self.quick_bar_open = !self.quick_bar_open;
                if self.quick_bar_open {
                    self.focus_pending = true;
                } else {
                    self.quick_query.clear();
                }
                Task::none()
            }
            Message::QuickQueryChanged(value) => {
                self.quick_query = value;
                Task::none()
            }
            Message::QuickSubmit => {
                let query = self.quick_query.trim().to_string();
                if query.is_empty() {
                    return Task::none();
                }
                if self.media.find_sticker(&query).is_some() {
                    self.send_sticker_query(&query);
                    self.quick_query.clear();
                } else if self.media.find_sound(&query).is_some() {
                    self.play_sound_query(&query);
                    self.quick_query.clear();
                } else {
                    self.notify(format!("No sound or sticker matches '{query}'"));
                }
                Task::none()
            }
            Message::ThemeSelected(theme) => {
                self.config.theme = theme;
                self.save_config();
                self.notify(format!("Theme: {}", theme.label()));
                Task::none()
            }
            Message::DisplayNameChanged(value) => {
                self.config.display_name = value;
                Task::none()
            }
            Message::ApplyDisplayName => {
                let name = self.config.display_name.trim().to_string();
                let name = if name.is_empty() {
                    "Player".to_string()
                } else {
                    name
                };
                self.config.display_name = name.clone();
                let _ = self.net.cmd_tx.send(NetCommand::SetDisplayName(name));
                self.save_config();
                self.notify(format!("Display name set to {}", self.config.display_name));
                Task::none()
            }
            Message::InputDeviceSelected(selected) => {
                self.config.input_device = if selected == SYSTEM_DEFAULT {
                    None
                } else {
                    Some(selected)
                };
                self.audio.restart_devices(
                    self.config.input_device.as_deref(),
                    self.config.output_device.as_deref(),
                );
                self.save_config();
                self.notify("Input device updated");
                Task::none()
            }
            Message::OutputDeviceSelected(selected) => {
                self.config.output_device = if selected == SYSTEM_DEFAULT {
                    None
                } else {
                    Some(selected)
                };
                self.audio.restart_devices(
                    self.config.input_device.as_deref(),
                    self.config.output_device.as_deref(),
                );
                self.save_config();
                self.notify("Output device updated");
                Task::none()
            }
            Message::RefreshDevices => {
                self.input_devices = list_input_devices();
                self.output_devices = list_output_devices();
                self.notify("Audio device list refreshed");
                Task::none()
            }
            Message::VADThreshold(value) => {
                self.config.vad_threshold = value.clamp(0.001, 0.25);
                self.sync_audio_settings();
                self.save_config();
                Task::none()
            }
            Message::MicGain(value) => {
                self.config.mic_gain = value.clamp(0.0, 3.0);
                self.sync_audio_settings();
                self.save_config();
                Task::none()
            }
            Message::MasterVolume(value) => {
                self.config.master_voice_volume = value.clamp(0.0, 2.0);
                self.sync_audio_settings();
                self.save_config();
                Task::none()
            }
            Message::LocalSoundboardVolume(value) => {
                self.config.local_soundboard_volume = value.clamp(0.0, 2.0);
                self.sync_audio_settings();
                self.save_config();
                Task::none()
            }
            Message::RemoteSoundboardVolume(value) => {
                self.config.remote_soundboard_volume = value.clamp(0.0, 2.0);
                self.sync_audio_settings();
                self.save_config();
                Task::none()
            }
            Message::PushToTalkToggled(value) => {
                self.config.push_to_talk = value;
                self.sync_audio_settings();
                self.save_config();
                Task::none()
            }
            Message::PttKeyChanged(value) => {
                self.config.ptt_key = value;
                self.update_hotkeys();
                Task::none()
            }
            Message::ToggleOverlay(value) => {
                self.config.overlay_enabled = value;
                self.sync_overlay_settings();
                self.save_config();
                Task::none()
            }
            Message::OverlayCornerSelected(corner) => {
                self.config.overlay_corner = corner;
                self.sync_overlay_settings();
                self.save_config();
                Task::none()
            }
            Message::OverlaySize(value) => {
                self.config.overlay_size = value.round() as u32;
                self.sync_overlay_settings();
                self.save_config();
                Task::none()
            }
            Message::OverlayDuration(value) => {
                self.config.overlay_duration_ms = value.round() as u64;
                self.sync_overlay_settings();
                self.save_config();
                Task::none()
            }
            Message::OverlayMargin(value) => {
                self.config.overlay_margin = value.round() as i32;
                self.sync_overlay_settings();
                self.save_config();
                Task::none()
            }
            Message::ToggleAutoSyncStickers(value) => {
                self.config.auto_sync_stickers = value;
                self.auto_sync.stickers.store(value, Ordering::Relaxed);
                self.save_config();
                if value {
                    let _ = self.net.cmd_tx.send(NetCommand::BroadcastInventory);
                }
                Task::none()
            }
            Message::ToggleAutoSyncSounds(value) => {
                self.config.auto_sync_sounds = value;
                self.auto_sync.sounds.store(value, Ordering::Relaxed);
                self.save_config();
                if value {
                    let _ = self.net.cmd_tx.send(NetCommand::BroadcastInventory);
                }
                Task::none()
            }
            Message::BroadcastInventory => {
                let _ = self.net.cmd_tx.send(NetCommand::BroadcastInventory);
                self.notify("Shared your soundboard & sticker inventory");
                Task::none()
            }
            Message::NewHotkeyKindSelected(kind) => {
                self.new_hk_kind = kind;
                Task::none()
            }
            Message::NewHotkeyComboChanged(value) => {
                self.new_hk_combo = value;
                Task::none()
            }
            Message::NewHotkeyArgChanged(value) => {
                self.new_hk_arg = value;
                Task::none()
            }
            Message::AddHotkey => {
                let combo = self.new_hk_combo.trim().to_string();
                if combo.is_empty() {
                    self.notify("Enter a key combo like Alt+1 or F8");
                    return Task::none();
                }
                if self.new_hk_kind.needs_arg() && self.new_hk_arg.trim().is_empty() {
                    self.notify("Enter the sound or sticker name for this hotkey");
                    return Task::none();
                }
                let action = match self.new_hk_kind {
                    NewHotkeyKind::SendSticker => {
                        HotkeyAction::SendSticker(self.new_hk_arg.trim().to_string())
                    }
                    NewHotkeyKind::PlaySound => {
                        HotkeyAction::PlaySound(self.new_hk_arg.trim().to_string())
                    }
                    NewHotkeyKind::StopSounds => HotkeyAction::StopSounds,
                    NewHotkeyKind::ToggleMute => HotkeyAction::ToggleMute,
                    NewHotkeyKind::ToggleDeafen => HotkeyAction::ToggleDeafen,
                    NewHotkeyKind::ToggleQuickBar => HotkeyAction::ToggleQuickBar,
                };
                self.config.hotkeys.push(HotkeyBinding { combo, action });
                self.new_hk_arg.clear();
                self.update_hotkeys();
                self.notify("Hotkey added");
                Task::none()
            }
            Message::RemoveHotkey(idx) => {
                if idx < self.config.hotkeys.len() {
                    self.config.hotkeys.remove(idx);
                    self.update_hotkeys();
                }
                Task::none()
            }
            Message::SoundSearchChanged(value) => {
                self.sound_search = value;
                Task::none()
            }
            Message::StickerSearchChanged(value) => {
                self.sticker_search = value;
                Task::none()
            }
            Message::ClearToast => {
                self.toast = None;
                Task::none()
            }
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let content = column![self.view_header(), self.view_body(),]
            .width(Length::Fill)
            .height(Length::Fill);

        container(
            iced::widget::row![self.view_rail(), self.view_sidebar(), content,]
                .height(Length::Fill)
                .width(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .style(app_background)
        .into()
    }

    fn view_rail(&self) -> Element<'_, Message> {
        let selected = self.active_group_idx();
        let mut rail = column![].spacing(10).padding(Padding::from([14, 10]));
        rail = rail.push(
            container(icon(Icon::Headphones, 21.0, IconTint::White))
                .width(Length::Fixed(42.0))
                .height(Length::Fixed(42.0))
                .center_x(Length::Fixed(42.0))
                .center_y(Length::Fixed(42.0))
                .style(|_theme| ContainerStyle {
                    background: Some(Color::from_rgb8(0x58, 0x65, 0xF2).into()),
                    border: border::rounded(14),
                    ..ContainerStyle::default()
                }),
        );
        rail = rail.push(space().height(4));

        for (idx, group) in self.config.groups.iter().enumerate() {
            let active = idx == selected;
            let tooltip = group.name.clone();
            let badge = if group.badge.is_empty() {
                make_badge(&group.name)
            } else {
                group.badge.clone()
            };
            let color = Color::from_rgb8(0x58, 0x65, 0xF2);
            let btn = button(
                container(text(badge).size(14).color(Color::WHITE).font(bold_font()))
                    .width(Length::Fixed(42.0))
                    .height(Length::Fixed(42.0))
                    .center_x(Length::Fixed(42.0))
                    .center_y(Length::Fixed(42.0))
                    .style(move |theme: &Theme| {
                        let extended = theme.extended_palette();
                        ContainerStyle {
                            background: Some(
                                if active {
                                    color
                                } else {
                                    extended.background.weak.color
                                }
                                .into(),
                            ),
                            border: border::rounded(15),
                            ..ContainerStyle::default()
                        }
                    }),
            )
            .padding(0)
            .style(blank_button)
            .on_press(Message::SelectGroup(idx));
            rail = rail.push(iced::widget::tooltip(
                btn,
                container(text(tooltip).size(12))
                    .padding(8)
                    .style(tooltip_style),
                iced::widget::tooltip::Position::Right,
            ));
        }

        rail = rail.push(
            button(icon(
                Icon::Plus,
                20.0,
                if self.add_group_open {
                    IconTint::Primary
                } else {
                    IconTint::Muted
                },
            ))
            .width(42)
            .height(42)
            .padding(0)
            .style(nav_button(self.add_group_open))
            .on_press(Message::ToggleAddGroup),
        );
        rail = rail.push(space().height(Length::Fill));
        rail = rail.push(
            button(icon(
                Icon::Settings,
                18.0,
                if self.tab == Tab::Settings {
                    IconTint::Primary
                } else {
                    IconTint::Muted
                },
            ))
            .width(42)
            .height(42)
            .padding(0)
            .style(nav_button(self.tab == Tab::Settings))
            .on_press(Message::SelectTab(Tab::Settings)),
        );

        container(rail)
            .width(Length::Fixed(RAIL_WIDTH))
            .height(Length::Fill)
            .padding(Padding::from([0, 0]))
            .style(rail_background)
            .into()
    }

    fn view_sidebar(&self) -> Element<'_, Message> {
        let group = self.active_group();
        let group_name = group
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "Main Squad".into());
        let members = group.map(|g| g.members.len()).unwrap_or(0);
        let online = self.roster().iter().filter(|u| u.connected).count();

        let mut sidebar = column![].spacing(4).padding(Padding::from([0, 10]));

        // Squad header
        let active_idx = self.active_group_idx();
        let mut header_row = row![column![
            text(group_name).size(15).font(bold_font()),
            text(format!("{} member(s) · {online} online", members))
                .size(11)
                .style(muted_text),
        ]
        .spacing(2)
        .width(Length::Fill),]
        .align_y(Alignment::Center);
        if self.config.groups.len() > 1 {
            header_row = header_row.push(
                button(icon(Icon::Close, 12.0, IconTint::Danger))
                    .padding(Padding::from([4, 6]))
                    .style(ghost_button)
                    .on_press(Message::RemoveGroup(active_idx)),
            );
        }
        sidebar = sidebar.push(
            container(header_row)
                .width(Length::Fill)
                .padding(Padding::from([18, 10]))
                .style(|theme| ContainerStyle {
                    border: Border {
                        color: theme.extended_palette().background.strongest.color,
                        width: 0.0,
                        radius: 0.0.into(),
                    },
                    ..ContainerStyle::default()
                }),
        );
        if self.add_group_open {
            sidebar = sidebar.push(
                container(
                    column![
                        text_input("New squad name", &self.new_group_name)
                            .on_input(Message::NewGroupNameChanged)
                            .on_submit(Message::AddGroup)
                            .padding(Padding::from([6, 8])),
                        row![
                            button(text("Create").size(11).color(Color::WHITE))
                                .padding(Padding::from([4, 8]))
                                .style(primary_button)
                                .on_press(Message::AddGroup),
                            button(text("Cancel").size(11))
                                .padding(Padding::from([4, 8]))
                                .style(ghost_button)
                                .on_press(Message::ToggleAddGroup),
                        ]
                        .spacing(6),
                    ]
                    .spacing(6),
                )
                .width(Length::Fill)
                .padding(Padding::from([4, 10])),
            );
        }

        // Channel list
        sidebar = sidebar.push(
            container(
                text("CHANNELS")
                    .size(10)
                    .font(bold_font())
                    .style(muted_text),
            )
            .width(Length::Fill)
            .padding(Padding::from([2, 10])),
        );
        for tab in [Tab::Chat, Tab::Soundboard, Tab::Stickers] {
            let active = self.tab == tab;
            let mut item = row![
                icon(
                    tab.icon(),
                    15.0,
                    if active {
                        IconTint::Primary
                    } else {
                        IconTint::Muted
                    }
                ),
                text(tab.label()).size(13.5),
            ]
            .spacing(9)
            .align_y(Alignment::Center)
            .width(Length::Fill);
            if tab == Tab::Chat && self.chat_unread > 0 {
                item = item.push(
                    container(text(self.chat_unread.to_string()).size(10))
                        .padding(Padding::from([1, 6]))
                        .style(chip_style),
                );
            }
            sidebar = sidebar.push(
                button(item)
                    .width(Length::Fill)
                    .padding(Padding::from([7, 10]))
                    .style(nav_button(active))
                    .on_press(Message::SelectTab(tab)),
            );
        }

        sidebar = sidebar.push(space().height(8));
        sidebar = sidebar.push(
            container(text("VOICE").size(10).font(bold_font()).style(muted_text))
                .width(Length::Fill)
                .padding(Padding::from([2, 10])),
        );

        let roster = self.roster();
        if roster.is_empty() {
            sidebar = sidebar.push(
                container(
                    text("No one here yet.\nAdd squad members in Settings.")
                        .size(12)
                        .style(muted_text),
                )
                .padding(Padding::from([8, 10])),
            );
        } else {
            for user in roster {
                sidebar = sidebar.push(self.view_roster_user(user));
            }
        }

        sidebar = sidebar.push(space().height(Length::Fill));

        // Self / voice controls
        let muted = self.audio.shared.muted.load(Ordering::Relaxed);
        let deafened = self.audio.shared.deafened.load(Ordering::Relaxed);
        let mic = self.audio.shared.mic_level();
        let self_color = Color::from_rgb8(0x58, 0x65, 0xF2);
        let initials = make_badge(&self.config.display_name);

        let mic_label = if muted { "Unmute" } else { "Mute" };
        let deafen_label = if deafened { "Undeafen" } else { "Deafen" };
        let mic_icon = if muted { Icon::MicOff } else { Icon::Mic };
        let deafen_icon = if deafened {
            Icon::HeadphonesOff
        } else {
            Icon::Headphones
        };
        let mic_tint = if muted {
            IconTint::White
        } else {
            IconTint::Base
        };
        let deafen_tint = if deafened {
            IconTint::White
        } else {
            IconTint::Base
        };

        let level = ((mic.clamp(0.0, 1.0) * 100.0) as u16).clamp(2, 100);
        let remainder = 100 - level;
        let mut meter = iced::widget::row![container(text(""))
            .width(Length::FillPortion(level))
            .height(Length::Fill)
            .style(move |theme: &Theme| ContainerStyle {
                background: Some(
                    if muted {
                        theme.extended_palette().background.strong.color
                    } else {
                        theme.extended_palette().success.base.color
                    }
                    .into(),
                ),
                ..ContainerStyle::default()
            })]
        .height(Length::Fixed(3.0));
        if remainder > 0 {
            meter = meter.push(
                container(text(""))
                    .width(Length::FillPortion(remainder))
                    .height(Length::Fill),
            );
        }
        let meter = container(meter)
            .width(Length::Fill)
            .height(Length::Fixed(3.0))
            .style(|theme: &Theme| ContainerStyle {
                background: Some(theme.extended_palette().background.strong.color.into()),
                border: border::rounded(2),
                ..ContainerStyle::default()
            });

        let panel = column![
            iced::widget::row![
                container(
                    text(initials)
                        .size(12)
                        .color(Color::WHITE)
                        .font(bold_font())
                )
                .width(Length::Fixed(34.0))
                .height(Length::Fixed(34.0))
                .center_x(Length::Fixed(34.0))
                .center_y(Length::Fixed(34.0))
                .style(move |_| ContainerStyle {
                    background: Some(self_color.into()),
                    border: border::rounded(12),
                    ..ContainerStyle::default()
                }),
                column![
                    text(self.config.display_name.clone())
                        .size(13)
                        .font(bold_font())
                        .width(Length::Fill),
                    text(if muted {
                        "Microphone muted"
                    } else if self.config.push_to_talk {
                        "Push-to-talk"
                    } else {
                        "Voice active"
                    })
                    .size(10.5)
                    .style(muted_text)
                    .width(Length::Fill),
                ]
                .spacing(1)
                .width(Length::Fill),
            ]
            .spacing(9)
            .align_y(Alignment::Center),
            meter,
            iced::widget::row![
                button(icon_label(mic_icon, mic_label, 14.0, 11.0, mic_tint))
                    .width(Length::FillPortion(1))
                    .height(Length::Fixed(32.0))
                    .padding(Padding::from([0, 4]))
                    .style(if muted { danger_button } else { ghost_button })
                    .on_press(Message::ToggleMute),
                button(icon_label(
                    deafen_icon,
                    deafen_label,
                    14.0,
                    11.0,
                    deafen_tint
                ))
                .width(Length::FillPortion(1))
                .height(Length::Fixed(32.0))
                .padding(Padding::from([0, 4]))
                .style(if deafened {
                    danger_button
                } else {
                    ghost_button
                })
                .on_press(Message::ToggleDeafen),
                button(icon(Icon::Settings, 13.0, IconTint::Muted))
                    .width(Length::Fixed(32.0))
                    .height(Length::Fixed(32.0))
                    .padding(0)
                    .style(ghost_button)
                    .on_press(Message::SelectTab(Tab::Settings)),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        ]
        .spacing(8)
        .padding(Padding::from([10, 10]));

        sidebar = sidebar.push(
            container(panel)
                .width(Length::Fill)
                .style(|theme| ContainerStyle {
                    background: Some(theme.extended_palette().background.strongest.color.into()),
                    border: border::rounded(12),
                    ..ContainerStyle::default()
                })
                .padding(Padding::from([2, 2])),
        );
        sidebar = sidebar.push(space().height(8));

        container(sidebar)
            .width(Length::Fixed(SIDEBAR_WIDTH))
            .height(Length::Fill)
            .style(sidebar_background)
            .into()
    }

    fn view_roster_user(&self, user: RosterUser) -> Element<'_, Message> {
        let initial = make_badge(&user.name);
        let color = if user.connected {
            Color::from_rgb8(0x23, 0xA5, 0x5A)
        } else {
            Color::from_rgb8(0x80, 0x84, 0x8C)
        };
        let status = if user.speaking {
            "speaking"
        } else if user.muted {
            "muted"
        } else if user.connected {
            "in voice"
        } else {
            "offline"
        };

        let mut action = row![].spacing(4).align_y(Alignment::Center);
        if let Some(addr) = user.addr {
            if user.connected {
                action = action.push(
                    button(icon(
                        if user.muted { Icon::MicOff } else { Icon::Mic },
                        13.0,
                        IconTint::Muted,
                    ))
                    .width(Length::Fixed(26.0))
                    .height(Length::Fixed(26.0))
                    .padding(0)
                    .style(ghost_button)
                    .on_press(Message::TogglePeerMute(addr)),
                );
                action = action.push(
                    button(icon(Icon::Close, 13.0, IconTint::Danger))
                        .width(Length::Fixed(26.0))
                        .height(Length::Fixed(26.0))
                        .padding(0)
                        .style(ghost_button)
                        .on_press(Message::DisconnectPeer(addr)),
                );
            } else {
                action = action.push(
                    button(icon(Icon::Plus, 13.0, IconTint::Muted))
                        .width(Length::Fixed(26.0))
                        .height(Length::Fixed(26.0))
                        .padding(0)
                        .style(ghost_button)
                        .on_press(Message::ConnectMember(addr.to_string())),
                );
            }
        }

        container(
            iced::widget::row![
                container(text(initial).size(10).color(Color::WHITE))
                    .width(Length::Fixed(30.0))
                    .height(Length::Fixed(30.0))
                    .center_x(Length::Fixed(30.0))
                    .center_y(Length::Fixed(30.0))
                    .style(move |_| ContainerStyle {
                        background: Some(color.into()),
                        border: border::rounded(10),
                        ..ContainerStyle::default()
                    }),
                column![
                    text(user.name).size(12.5).width(Length::Fill),
                    text(status).size(10).style(muted_text),
                ]
                .spacing(0)
                .width(Length::Fill),
                action,
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding(Padding::from([5, 6]))
        .into()
    }

    fn view_header(&self) -> Element<'_, Message> {
        let subtitle = match self.tab {
            Tab::Chat => "Peer-to-peer chat · media of any size · stored locally",
            Tab::Soundboard => "Unlimited soundboard · synced with your squad",
            Tab::Stickers => "Stickers up to 10 MB · synced with your squad",
            Tab::Settings => "Identity, audio, theme, overlay & hotkeys",
        };

        let mut actions = iced::widget::row![].spacing(8);
        if self.tab == Tab::Chat {
            actions = actions.push(
                button(icon_label(
                    Icon::Image,
                    "Share media",
                    14.0,
                    12.0,
                    IconTint::White,
                ))
                .padding(Padding::from([7, 14]))
                .style(primary_button)
                .on_press(Message::PickMedia),
            );
        }
        actions = actions.push(
            button(icon_label(
                Icon::Bolt,
                "Quick bar",
                14.0,
                12.0,
                if self.quick_bar_open {
                    IconTint::Primary
                } else {
                    IconTint::Base
                },
            ))
            .padding(Padding::from([7, 12]))
            .style(nav_button(self.quick_bar_open))
            .on_press(Message::ToggleQuickBar),
        );

        let title_row = iced::widget::row![
            icon(self.tab.icon(), 18.0, IconTint::Muted),
            text(self.tab.channel()).size(16).font(bold_font()),
            container(text("")).width(Length::Fill),
            actions,
        ]
        .align_y(Alignment::Center)
        .spacing(10);

        let header = column![
            title_row,
            container(text(subtitle).size(11).style(muted_text)).padding(Padding::from([0, 28])),
        ]
        .spacing(4)
        .padding(Padding::from([14, 20]));

        container(header)
            .width(Length::Fill)
            .style(header_style)
            .into()
    }

    fn view_body(&self) -> Element<'_, Message> {
        let mut body = column![].width(Length::Fill).height(Length::Fill);
        if self.quick_bar_open {
            body = body.push(self.view_quick_bar());
        }
        if let Some((message, _)) = &self.toast {
            body = body.push(self.view_toast(message));
        }
        let content = match self.tab {
            Tab::Chat => self.view_chat(),
            Tab::Soundboard => self.view_soundboard(),
            Tab::Stickers => self.view_stickers(),
            Tab::Settings => self.view_settings(),
        };
        body = body.push(content);
        body.into()
    }

    fn view_toast<'a>(&self, message: &'a str) -> Element<'a, Message> {
        container(
            iced::widget::row![
                text(message).size(12).width(Length::Fill),
                button(icon(Icon::Close, 13.0, IconTint::Base))
                    .width(Length::Fixed(28.0))
                    .height(Length::Fixed(28.0))
                    .padding(0)
                    .style(ghost_button)
                    .on_press(Message::ClearToast),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding(Padding::from([8, 20]))
        .style(|theme| {
            let extended = theme.extended_palette();
            ContainerStyle {
                background: Some(extended.primary.weak.color.into()),
                text_color: Some(extended.primary.weak.text),
                ..ContainerStyle::default()
            }
        })
        .into()
    }

    fn view_quick_bar(&self) -> Element<'_, Message> {
        let query = self.quick_query.to_lowercase();
        let matches_sounds = self
            .sounds
            .iter()
            .filter(|s| query.is_empty() || s.name.to_lowercase().contains(&query))
            .take(6)
            .collect::<Vec<_>>();
        let matches_stickers = self
            .stickers
            .iter()
            .filter(|s| query.is_empty() || s.name.to_lowercase().contains(&query))
            .take(6)
            .collect::<Vec<_>>();

        let mut chip_items: Vec<Element<'_, Message>> = Vec::new();
        for sound in matches_sounds {
            chip_items.push(
                button(icon_label(
                    Icon::Play,
                    sound.name.clone(),
                    11.0,
                    11.0,
                    IconTint::Base,
                ))
                .padding(Padding::from([4, 8]))
                .style(ghost_button)
                .on_press(Message::PlaySound(sound.name.clone()))
                .into(),
            );
        }
        for sticker in matches_stickers {
            chip_items.push(
                button(icon_label(
                    Icon::Stickers,
                    sticker.name.clone(),
                    11.0,
                    11.0,
                    IconTint::Base,
                ))
                .padding(Padding::from([4, 8]))
                .style(ghost_button)
                .on_press(Message::SendSticker(sticker.name.clone()))
                .into(),
            );
        }
        let chips = row(chip_items).spacing(6).wrap();

        container(
            column![
                iced::widget::row![
                    icon(Icon::Search, 15.0, IconTint::Muted),
                    text_input(
                        "Quick play: type a sound or sticker name…",
                        &self.quick_query
                    )
                    .on_input(Message::QuickQueryChanged)
                    .on_submit(Message::QuickSubmit)
                    .padding(Padding::from([8, 10]))
                    .width(Length::Fill),
                    button(icon_label(
                        Icon::Send,
                        "Play / Send",
                        13.0,
                        12.0,
                        IconTint::White,
                    ))
                    .padding(Padding::from([8, 14]))
                    .style(primary_button)
                    .on_press(Message::QuickSubmit),
                    button(icon_label(Icon::Close, "Close", 13.0, 12.0, IconTint::Base,))
                        .padding(Padding::from([8, 12]))
                        .style(ghost_button)
                        .on_press(Message::ToggleQuickBar),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                chips,
            ]
            .spacing(8),
        )
        .width(Length::Fill)
        .padding(Padding::from([10, 20]))
        .style(|theme| ContainerStyle {
            background: Some(theme.extended_palette().background.weak.color.into()),
            border: Border {
                color: theme.extended_palette().background.strong.color,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..ContainerStyle::default()
        })
        .into()
    }

    fn view_chat(&self) -> Element<'_, Message> {
        let mut timeline = column![].spacing(2).padding(Padding::from([18, 24]));

        if self.chats.is_empty() {
            timeline = timeline.push(self.view_chat_welcome());
        } else {
            let mut last_sender = String::new();
            for entry in &self.chats {
                let grouped = last_sender == entry.sender;
                timeline = timeline.push(self.view_chat_entry(entry, grouped));
                last_sender = entry.sender.clone();
            }
        }

        let timeline = scrollable(timeline)
            .id(CHAT_SCROLL_ID)
            .height(Length::Fill)
            .width(Length::Fill)
            .style(chat_scroll_style);

        let mut composer = column![].spacing(8);

        if self.sticker_drawer_open {
            let mut sticker_items: Vec<Element<'_, Message>> = Vec::new();
            for sticker in self.stickers.iter().take(18) {
                let content: Element<'_, Message> = match self.sticker_handle(sticker) {
                    Some(handle) => image(handle)
                        .width(Length::Fixed(58.0))
                        .height(Length::Fixed(58.0))
                        .content_fit(ContentFit::Contain)
                        .into(),
                    None => container(text("?").size(18))
                        .center(58)
                        .style(card_style)
                        .into(),
                };
                sticker_items.push(
                    button(content)
                        .padding(4)
                        .style(sticker_button)
                        .on_press(Message::SendSticker(sticker.name.clone()))
                        .into(),
                );
            }
            if self.stickers.is_empty() {
                sticker_items.push(
                    text("No stickers yet. Add some in the Stickers tab.")
                        .size(12)
                        .style(muted_text)
                        .into(),
                );
            }
            let stickers = row(sticker_items).spacing(8).wrap();
            composer = composer.push(
                container(
                    iced::widget::row![
                        text("Send a sticker").size(12).font(bold_font()),
                        container(text("")).width(Length::Fill),
                        button(icon(Icon::Close, 13.0, IconTint::Base))
                            .width(Length::Fixed(28.0))
                            .height(Length::Fixed(28.0))
                            .padding(0)
                            .style(ghost_button)
                            .on_press(Message::ToggleStickerDrawer),
                    ]
                    .align_y(Alignment::Center),
                )
                .width(Length::Fill)
                .padding(Padding::from([8, 12]))
                .style(card_style),
            );
            composer = composer.push(stickers);
        }

        composer = composer.push(
            container(
                iced::widget::row![
                    button(icon(Icon::Plus, 19.0, IconTint::Muted))
                        .width(Length::Fixed(38.0))
                        .height(Length::Fixed(38.0))
                        .padding(0)
                        .style(ghost_button)
                        .on_press(Message::PickMedia),
                    button(icon(
                        Icon::Stickers,
                        18.0,
                        if self.sticker_drawer_open {
                            IconTint::Primary
                        } else {
                            IconTint::Muted
                        },
                    ))
                    .width(Length::Fixed(38.0))
                    .height(Length::Fixed(38.0))
                    .padding(0)
                    .style(nav_button(self.sticker_drawer_open))
                    .on_press(Message::ToggleStickerDrawer),
                    text_input(
                        &format!("Message #{}", self.tab.channel()),
                        &self.chat_input,
                    )
                    .on_input(Message::ChatInputChanged)
                    .on_submit(Message::SubmitChat)
                    .padding(Padding::from([9, 12]))
                    .width(Length::Fill),
                    button(icon_label(Icon::Send, "Send", 13.0, 13.0, IconTint::White,))
                        .padding(Padding::from([9, 18]))
                        .style(primary_button)
                        .on_press(Message::SubmitChat),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding(Padding::from([2, 2]))
            .style(composer_style),
        );

        let composer_wrap = container(composer)
            .width(Length::Fill)
            .padding(Padding::from([10, 24]))
            .style(|theme| ContainerStyle {
                background: Some(theme.extended_palette().background.base.color.into()),
                ..ContainerStyle::default()
            });

        column![timeline, composer_wrap]
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    }

    fn view_chat_welcome(&self) -> Element<'_, Message> {
        let group = self
            .active_group()
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "Main Squad".into());
        let hint = if self.config.groups.iter().any(|g| !g.members.is_empty()) {
            "Voice and chat are peer-to-peer over Tailscale. Share a meme, drop an airhorn, or just hang out."
        } else {
            "Add your friends' Tailscale IPs in Settings, then invite them from the member list."
        };

        container(
            column![
                container(text(make_badge(&group)).size(22).color(Color::WHITE).font(bold_font()))
                    .width(Length::Fixed(64.0))
                    .height(Length::Fixed(64.0))
                    .center_x(Length::Fixed(64.0))
                    .center_y(Length::Fixed(64.0))
                    .style(|_| ContainerStyle {
                        background: Some(Color::from_rgb8(0x58, 0x65, 0xF2).into()),
                        border: border::rounded(20),
                        ..ContainerStyle::default()
                    }),
                text(format!("Welcome to {group}"))
                    .size(22)
                    .font(bold_font()),
                text("This is the start of your squad's chat. Messages are stored locally on this machine.")
                    .size(13)
                    .style(muted_text),
                text(hint).size(12).style(muted_text),
                iced::widget::row![
                    button(icon_label(
                        Icon::Image,
                        "Share media",
                        14.0,
                        12.0,
                        IconTint::White,
                    ))
                    .padding(Padding::from([8, 16]))
                    .style(primary_button)
                    .on_press(Message::PickMedia),
                    button(icon_label(
                        Icon::Stickers,
                        "Send a sticker",
                        14.0,
                        12.0,
                        IconTint::Base,
                    ))
                    .padding(Padding::from([8, 16]))
                    .style(ghost_button)
                    .on_press(Message::ToggleStickerDrawer),
                    button(icon_label(
                        Icon::Users,
                        "Add squad member",
                        14.0,
                        12.0,
                        IconTint::Base,
                    ))
                    .padding(Padding::from([8, 16]))
                    .style(ghost_button)
                    .on_press(Message::SelectTab(Tab::Settings)),
                ]
                .spacing(8),
            ]
            .spacing(12)
            .align_x(Alignment::Center),
        )
        .max_width(560)
        .padding(28)
        .into()
    }

    fn view_chat_entry<'a>(&'a self, entry: &'a ChatEntry, grouped: bool) -> Element<'a, Message> {
        if let ChatBody::System { text: message } = &entry.body {
            return container(text(message).size(11.5).style(muted_text))
                .width(Length::Fill)
                .padding(Padding::from([6, 0]))
                .align_x(Alignment::Center)
                .into();
        }

        let sender_color = sender_color(&entry.sender, entry.is_self);
        let initials = make_badge(&entry.sender);

        let avatar: Element<'_, Message> = if grouped {
            container(text("")).width(Length::Fixed(38.0)).into()
        } else {
            container(
                text(initials)
                    .size(12)
                    .color(Color::WHITE)
                    .font(bold_font()),
            )
            .width(Length::Fixed(38.0))
            .height(Length::Fixed(38.0))
            .center_x(Length::Fixed(38.0))
            .center_y(Length::Fixed(38.0))
            .style(move |_| ContainerStyle {
                background: Some(sender_color.into()),
                border: border::rounded(14),
                ..ContainerStyle::default()
            })
            .into()
        };

        let body: Element<'_, Message> = match &entry.body {
            ChatBody::Text { text: message } => text(message.clone())
                .size(14)
                .width(Length::Fill)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
            ChatBody::System { text: message } => {
                text(message.clone()).size(12).style(muted_text).into()
            }
            ChatBody::Sticker { label, path, hash } => {
                let content: Element<'_, Message> =
                    match self.sticker_handle_for_hash(hash, label, Some(path)) {
                        Some(handle) => image(handle)
                            .width(Length::Fixed(148.0))
                            .height(Length::Fixed(148.0))
                            .content_fit(ContentFit::Contain)
                            .into(),
                        None => container(icon_label(
                            Icon::Stickers,
                            label.clone(),
                            14.0,
                            12.0,
                            IconTint::Muted,
                        ))
                        .padding(16)
                        .style(card_style)
                        .into(),
                    };
                button(content)
                    .padding(3)
                    .style(sticker_button)
                    .on_press(Message::OpenPath(path.clone()))
                    .into()
            }
            ChatBody::Media {
                name,
                path,
                size,
                is_image,
            } => {
                if *is_image && path.exists() {
                    match self.image_handle(path) {
                        Some(handle) => {
                            let image_el: Element<'_, Message> = image(handle)
                                .width(Length::Fixed(320.0))
                                .content_fit(ContentFit::Contain)
                                .border_radius(10)
                                .into();
                            column![
                                button(image_el)
                                    .padding(0)
                                    .style(sticker_button)
                                    .on_press(Message::OpenPath(path.clone())),
                                text(format!("{name} · {}", format_size(*size)))
                                    .size(10.5)
                                    .style(muted_text),
                            ]
                            .spacing(4)
                            .into()
                        }
                        None => file_card(name, *size, path.clone(), true),
                    }
                } else {
                    file_card(name, *size, path.clone(), false)
                }
            }
        };

        let mut header = iced::widget::row![
            text(entry.sender.clone())
                .size(13.5)
                .color(sender_color)
                .font(bold_font()),
            text(format_age_ms(entry.at_ms)).size(10).style(muted_text),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        if entry.is_self {
            header = header.push(
                container(text("you").size(9).style(muted_text))
                    .padding(Padding::from([1, 5]))
                    .style(chip_style),
            );
        }

        let content = if grouped {
            body
        } else {
            column![header, body].spacing(4).width(Length::Fill).into()
        };

        container(
            iced::widget::row![avatar, content]
                .spacing(10)
                .width(Length::Fill),
        )
        .width(Length::Fill)
        .padding(Padding::from([3, 0]))
        .into()
    }

    fn view_soundboard(&self) -> Element<'_, Message> {
        let filter = self.sound_search.to_lowercase();
        let filtered: Vec<&SoundEntry> = self
            .sounds
            .iter()
            .filter(|s| filter.is_empty() || s.name.to_lowercase().contains(&filter))
            .collect();

        let toolbar = iced::widget::row![
            text_input("Search sounds…", &self.sound_search)
                .on_input(Message::SoundSearchChanged)
                .padding(Padding::from([8, 10]))
                .width(Length::Fill),
            button(icon_label(
                Icon::Plus,
                "Add sounds",
                14.0,
                12.0,
                IconTint::White,
            ))
            .padding(Padding::from([8, 14]))
            .style(primary_button)
            .on_press(Message::PickSound),
            button(icon_label(
                Icon::Stop,
                "Stop all",
                12.0,
                12.0,
                IconTint::Base,
            ))
            .padding(Padding::from([8, 12]))
            .style(ghost_button)
            .on_press(Message::StopSounds),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let mut grid = column![].spacing(10);
        let mut row_items: Vec<Element<'_, Message>> = Vec::new();
        for sound in &filtered {
            row_items.push(self.sound_card(sound));
            if row_items.len() == 3 {
                grid = grid.push(
                    iced::widget::row(std::mem::take(&mut row_items))
                        .spacing(10)
                        .width(Length::Fill),
                );
            }
        }
        if !row_items.is_empty() {
            while row_items.len() < 3 {
                row_items.push(container(text("")).width(Length::Fill).into());
            }
            grid = grid.push(iced::widget::row(row_items).spacing(10).width(Length::Fill));
        }

        if filtered.is_empty() {
            grid = grid.push(
                container(
                    column![
                        text("No sounds yet").size(16).font(bold_font()),
                        text("Drop audio files into your soundboard or click Add sounds. There is no size limit.")
                            .size(12)
                            .style(muted_text),
                    ]
                    .spacing(6),
                )
                .padding(24)
                .style(card_style),
            );
        }

        let content = column![
            toolbar,
            text(format!(
                "{} sound(s) · played locally and streamed to the squad",
                self.sounds.len()
            ))
            .size(11)
            .style(muted_text),
        ]
        .spacing(10)
        .padding(Padding::from([16, 24]));

        column![
            content,
            scrollable(
                container(grid)
                    .padding(Padding::from([0, 24]))
                    .width(Length::Fill),
            )
            .height(Length::Fill)
            .style(chat_scroll_style),
        ]
        .height(Length::Fill)
        .into()
    }

    fn sound_card(&self, sound: &SoundEntry) -> Element<'_, Message> {
        let name = sound.name.clone();
        let path = sound.path.clone();
        container(
            column![
                button(
                    column![
                        icon(Icon::Play, 20.0, IconTint::Primary),
                        text(name).size(14).font(bold_font()),
                    ]
                    .spacing(7)
                    .align_x(Alignment::Start),
                )
                .width(Length::Fill)
                .padding(Padding::from([14, 14]))
                .style(sound_button)
                .on_press(Message::PlaySound(sound.name.clone())),
                iced::widget::row![
                    text("soundboard")
                        .size(10)
                        .style(muted_text)
                        .width(Length::Fill),
                    button(icon(Icon::Trash, 12.0, IconTint::Danger))
                        .width(Length::Fixed(26.0))
                        .height(Length::Fixed(26.0))
                        .padding(0)
                        .style(ghost_button)
                        .on_press(Message::DeleteMedia(path)),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(2),
        )
        .width(Length::Fill)
        .padding(6)
        .style(card_style)
        .into()
    }

    fn view_stickers(&self) -> Element<'_, Message> {
        let filter = self.sticker_search.to_lowercase();
        let filtered: Vec<&StickerEntry> = self
            .stickers
            .iter()
            .filter(|s| filter.is_empty() || s.name.to_lowercase().contains(&filter))
            .collect();

        let toolbar = iced::widget::row![
            text_input("Search stickers…", &self.sticker_search)
                .on_input(Message::StickerSearchChanged)
                .padding(Padding::from([8, 10]))
                .width(Length::Fill),
            button(icon_label(
                Icon::Plus,
                "Add stickers",
                14.0,
                12.0,
                IconTint::White,
            ))
            .padding(Padding::from([8, 14]))
            .style(primary_button)
            .on_press(Message::PickSticker),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let mut grid = column![].spacing(10);
        let mut row_items: Vec<Element<'_, Message>> = Vec::new();
        for sticker in &filtered {
            let content: Element<'_, Message> = match self.sticker_handle(sticker) {
                Some(handle) => image(handle)
                    .width(Length::Fixed(96.0))
                    .height(Length::Fixed(96.0))
                    .content_fit(ContentFit::Contain)
                    .into(),
                None => container(text("?").size(20))
                    .center(96)
                    .style(card_style)
                    .into(),
            };
            let path = sticker.path.clone();
            row_items.push(
                container(
                    column![
                        button(content)
                            .padding(6)
                            .style(sticker_button)
                            .on_press(Message::SendSticker(sticker.name.clone())),
                        iced::widget::row![
                            text(sticker.name.clone()).size(11.5).width(Length::Fill),
                            button(icon(Icon::Trash, 11.0, IconTint::Danger))
                                .width(Length::Fixed(24.0))
                                .height(Length::Fixed(24.0))
                                .padding(0)
                                .style(ghost_button)
                                .on_press(Message::DeleteMedia(path)),
                        ]
                        .align_y(Alignment::Center),
                    ]
                    .spacing(2),
                )
                .width(Length::Fill)
                .padding(6)
                .style(card_style)
                .into(),
            );
            if row_items.len() == 4 {
                grid = grid.push(
                    iced::widget::row(std::mem::take(&mut row_items))
                        .spacing(10)
                        .width(Length::Fill),
                );
            }
        }
        if !row_items.is_empty() {
            while row_items.len() < 4 {
                row_items.push(container(text("")).width(Length::Fill).into());
            }
            grid = grid.push(iced::widget::row(row_items).spacing(10).width(Length::Fill));
        }

        if filtered.is_empty() {
            grid = grid.push(
                container(
                    column![
                        text("No stickers yet").size(16).font(bold_font()),
                        text("Add PNG, JPG, WebP or GIF memes up to 10 MB. Click a sticker to send it to the squad.")
                            .size(12)
                            .style(muted_text),
                    ]
                    .spacing(6),
                )
                .padding(24)
                .style(card_style),
            );
        }

        let content = column![
            toolbar,
            text(format!(
                "{} sticker(s) · click to send · 10 MB per sticker",
                self.stickers.len()
            ))
            .size(11)
            .style(muted_text),
        ]
        .spacing(10)
        .padding(Padding::from([16, 24]));

        column![
            content,
            scrollable(
                container(grid)
                    .padding(Padding::from([0, 24]))
                    .width(Length::Fill),
            )
            .height(Length::Fill)
            .style(chat_scroll_style),
        ]
        .height(Length::Fill)
        .into()
    }

    fn view_settings(&self) -> Element<'_, Message> {
        let mut content = column![].spacing(14).padding(Padding::from([16, 24]));

        // Identity
        content = content.push(card(
            "Identity",
            column![
                labeled(
                    "Display name",
                    text_input("Your name", &self.config.display_name)
                        .on_input(Message::DisplayNameChanged)
                        .on_submit(Message::ApplyDisplayName)
                        .padding(Padding::from([8, 10])),
                ),
                iced::widget::row![
                    text(format!(
                        "UDP {} · Tailscale {} · IPC {}",
                        self.net.bound_port,
                        self.net.tailscale_ip.as_deref().unwrap_or("not detected"),
                        self.config.ipc_port
                    ))
                    .size(11)
                    .style(muted_text),
                    container(text("")).width(Length::Fill),
                    button(text("Apply name").size(11))
                        .padding(Padding::from([5, 10]))
                        .style(ghost_button)
                        .on_press(Message::ApplyDisplayName),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(10),
        ));

        if let Some(err) = &self.net.bind_error {
            content = content.push(
                container(text(err).size(12))
                    .width(Length::Fill)
                    .padding(Padding::from([10, 14]))
                    .style(danger_panel_style),
            );
        }

        // Theme
        content = content.push(card(
            "Appearance",
            column![
                labeled(
                    "Theme",
                    iced::widget::pick_list(
                        ThemeChoice::ALL,
                        Some(self.config.theme),
                        Message::ThemeSelected
                    )
                    .padding(Padding::from([7, 10]))
                    .width(Length::Fill),
                ),
                text("Themes apply instantly and are remembered on next launch.")
                    .size(11)
                    .style(muted_text),
            ]
            .spacing(8),
        ));

        // Audio
        let input_current = self
            .config
            .input_device
            .clone()
            .unwrap_or_else(|| SYSTEM_DEFAULT.to_string());
        let output_current = self
            .config
            .output_device
            .clone()
            .unwrap_or_else(|| SYSTEM_DEFAULT.to_string());
        let mut input_options = vec![SYSTEM_DEFAULT.to_string()];
        input_options.extend(self.input_devices.iter().cloned());
        let mut output_options = vec![SYSTEM_DEFAULT.to_string()];
        output_options.extend(self.output_devices.iter().cloned());

        let mut peer_volume_rows = column![].spacing(5);
        let mut has_peer_volume = false;
        let connected: Vec<RosterUser> = self
            .roster()
            .into_iter()
            .filter(|user| user.connected && user.addr.is_some())
            .collect();
        for user in connected {
            let Some(addr) = user.addr else { continue };
            has_peer_volume = true;
            let volume = self.peer_volumes.get(&addr).copied().unwrap_or(1.0);
            peer_volume_rows = peer_volume_rows.push(
                iced::widget::row![
                    text(format!("Peer · {}", user.name))
                        .size(12)
                        .style(muted_text)
                        .width(Length::Fixed(180.0)),
                    slider(0.0_f32..=2.0_f32, volume, move |value| {
                        Message::PeerVolumeChanged(addr, value)
                    })
                    .step(0.01_f32)
                    .width(Length::Fill),
                    text(format!("{:.0}%", volume * 100.0))
                        .size(11)
                        .style(muted_text)
                        .width(Length::Fixed(52.0))
                        .align_x(Alignment::End),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            );
        }
        if !has_peer_volume {
            peer_volume_rows = peer_volume_rows.push(
                text("Connect to a peer to adjust their voice volume individually.")
                    .size(11)
                    .style(muted_text),
            );
        }

        content = content.push(card(
            "Voice & audio",
            column![
                labeled(
                    "Microphone",
                    iced::widget::pick_list(
                        input_options,
                        Some(input_current),
                        Message::InputDeviceSelected
                    )
                    .padding(Padding::from([7, 10]))
                    .width(Length::Fill),
                ),
                labeled(
                    "Speaker",
                    iced::widget::pick_list(
                        output_options,
                        Some(output_current),
                        Message::OutputDeviceSelected
                    )
                    .padding(Padding::from([7, 10]))
                    .width(Length::Fill),
                ),
                iced::widget::row![
                    button(text("Refresh devices").size(11))
                        .padding(Padding::from([5, 10]))
                        .style(ghost_button)
                        .on_press(Message::RefreshDevices),
                    text(format!("Backend: {}", self.audio.backend_name))
                        .size(11)
                        .style(muted_text),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                text(
                    self.audio
                        .input_error
                        .clone()
                        .map(|err| format!("Microphone: {err}"))
                        .unwrap_or_else(|| "Microphone: running".to_string()),
                )
                .size(11)
                .style(muted_text),
                text(
                    self.audio
                        .output_error
                        .clone()
                        .map(|err| format!("Speaker: {err}"))
                        .unwrap_or_else(|| "Speaker: running".to_string()),
                )
                .size(11)
                .style(muted_text),
                slider_row(
                    "Voice gate",
                    slider(
                        0.001_f32..=0.15_f32,
                        self.config.vad_threshold,
                        Message::VADThreshold
                    )
                    .step(0.001_f32),
                    format!("{:.3}", self.config.vad_threshold),
                ),
                slider_row(
                    "Mic gain",
                    slider(0.0_f32..=3.0_f32, self.config.mic_gain, Message::MicGain)
                        .step(0.01_f32),
                    format!("{:.2}x", self.config.mic_gain),
                ),
                slider_row(
                    "Voice volume",
                    slider(
                        0.0_f32..=2.0_f32,
                        self.config.master_voice_volume,
                        Message::MasterVolume
                    )
                    .step(0.01_f32),
                    format!("{:.0}%", self.config.master_voice_volume * 100.0),
                ),
                slider_row(
                    "Soundboard (local)",
                    slider(
                        0.0_f32..=2.0_f32,
                        self.config.local_soundboard_volume,
                        Message::LocalSoundboardVolume
                    )
                    .step(0.01_f32),
                    format!("{:.0}%", self.config.local_soundboard_volume * 100.0),
                ),
                slider_row(
                    "Soundboard (remote)",
                    slider(
                        0.0_f32..=2.0_f32,
                        self.config.remote_soundboard_volume,
                        Message::RemoteSoundboardVolume
                    )
                    .step(0.01_f32),
                    format!("{:.0}%", self.config.remote_soundboard_volume * 100.0),
                ),
                container(text("Per-peer voice volume").size(11).style(muted_text))
                    .width(Length::Fill),
                peer_volume_rows,
                iced::widget::row![
                    toggler(self.config.push_to_talk)
                        .label("Push-to-talk")
                        .on_toggle(Message::PushToTalkToggled),
                    text_input("PTT key (e.g. AltRight)", &self.config.ptt_key)
                        .on_input(Message::PttKeyChanged)
                        .padding(Padding::from([6, 9]))
                        .width(Length::Fixed(190.0)),
                ]
                .spacing(14)
                .align_y(Alignment::Center),
            ]
            .spacing(9),
        ));

        // Squad members
        let idx = self.active_group_idx();
        let group_name = self
            .config
            .groups
            .get(idx)
            .map(|g| g.name.clone())
            .unwrap_or_default();
        let members = self
            .config
            .groups
            .get(idx)
            .map(|g| g.members.clone())
            .unwrap_or_default();

        let mut member_list = column![].spacing(6);
        for (member_idx, member) in members.iter().enumerate() {
            let live = self
                .peers()
                .into_iter()
                .find(|p| p.addr.to_string() == member.addr || p.name == member.name);
            let connected = live.map(|p| p.connected).unwrap_or(false);
            member_list = member_list.push(
                container(
                    iced::widget::row![
                        container(text(""))
                            .width(Length::Fixed(8.0))
                            .height(Length::Fixed(8.0))
                            .style(move |theme: &Theme| ContainerStyle {
                                background: Some(
                                    if connected {
                                        theme.extended_palette().success.base.color
                                    } else {
                                        theme.extended_palette().background.strong.color
                                    }
                                    .into(),
                                ),
                                border: border::rounded(4),
                                ..ContainerStyle::default()
                            }),
                        column![
                            text(member.name.clone()).size(12.5),
                            text(member.addr.clone()).size(10.5).style(muted_text),
                        ]
                        .spacing(0)
                        .width(Length::Fill),
                        button(text("connect").size(10))
                            .padding(Padding::from([3, 8]))
                            .style(ghost_button)
                            .on_press(Message::ConnectMember(member.addr.clone())),
                        button(text("remove").size(10))
                            .padding(Padding::from([3, 8]))
                            .style(danger_button)
                            .on_press(Message::RemoveMember(idx, member_idx)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .width(Length::Fill)
                .padding(Padding::from([6, 8]))
                .style(flat_row_style),
            );
        }
        if members.is_empty() {
            member_list = member_list.push(
                text("No saved members yet. Add a Tailscale IP below.")
                    .size(11.5)
                    .style(muted_text),
            );
        }

        let mut member_form = column![].spacing(8);
        member_form = member_form.push(
            iced::widget::row![
                text_input("Name (optional)", &self.member_name)
                    .on_input(Message::MemberNameChanged)
                    .padding(Padding::from([7, 10]))
                    .width(Length::FillPortion(1)),
                text_input("100.x.y.z:47777 or hostname", &self.member_addr)
                    .on_input(Message::MemberAddrChanged)
                    .on_submit(Message::AddMember)
                    .padding(Padding::from([7, 10]))
                    .width(Length::FillPortion(2)),
                button(text("Add & connect").size(11).color(Color::WHITE))
                    .padding(Padding::from([7, 11]))
                    .style(primary_button)
                    .on_press(Message::AddMember),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );

        content = content.push(card(
            "Squad members & auto-sync",
            column![
                iced::widget::row![
                    text(format!("Squad: {group_name}"))
                        .size(12)
                        .font(bold_font()),
                    container(text("")).width(Length::Fill),
                    toggler(self.config.auto_join_group)
                        .label("Auto-join on launch")
                        .on_toggle(Message::AutoJoinToggled),
                ]
                .align_y(Alignment::Center),
                member_list,
                member_form,
                container(text(""))
                    .height(Length::Fixed(1.0))
                    .width(Length::Fill)
                    .style(divider_style),
                toggler(self.config.auto_sync_stickers)
                    .label("Auto-sync stickers when people join")
                    .on_toggle(Message::ToggleAutoSyncStickers),
                toggler(self.config.auto_sync_sounds)
                    .label("Auto-sync soundboard when people join")
                    .on_toggle(Message::ToggleAutoSyncSounds),
                iced::widget::row![
                    text("Inventory is hashed and only missing files are transferred.")
                        .size(11)
                        .style(muted_text)
                        .width(Length::Fill),
                    button(text("Share inventory now").size(11))
                        .padding(Padding::from([5, 10]))
                        .style(ghost_button)
                        .on_press(Message::BroadcastInventory),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            ]
            .spacing(10),
        ));

        // Overlay
        content = content.push(card(
            "Sticker overlay",
            column![
                toggler(self.config.overlay_enabled)
                    .label("Show incoming stickers in a corner overlay")
                    .on_toggle(Message::ToggleOverlay),
                labeled(
                    "Corner",
                    iced::widget::pick_list(
                        OverlayCorner::ALL,
                        Some(self.config.overlay_corner),
                        Message::OverlayCornerSelected
                    )
                    .padding(Padding::from([7, 10]))
                    .width(Length::Fill),
                ),
                slider_row(
                    "Size",
                    slider(
                        64.0_f32..=320.0_f32,
                        self.config.overlay_size as f32,
                        Message::OverlaySize
                    )
                    .step(2.0_f32),
                    format!("{} px", self.config.overlay_size),
                ),
                slider_row(
                    "Duration",
                    slider(
                        800.0_f32..=15_000.0_f32,
                        self.config.overlay_duration_ms as f32,
                        Message::OverlayDuration
                    )
                    .step(100.0_f32),
                    format!("{:.1}s", self.config.overlay_duration_ms as f32 / 1000.0),
                ),
                slider_row(
                    "Margin",
                    slider(
                        0.0_f32..=96.0_f32,
                        self.config.overlay_margin as f32,
                        Message::OverlayMargin
                    )
                    .step(2.0_f32),
                    format!("{} px", self.config.overlay_margin),
                ),
            ]
            .spacing(9),
        ));

        // Hotkeys
        let status = self.hotkey_ctrl.status.lock().unwrap().clone();
        let mut hotkey_rows = column![].spacing(6);
        for (hk_idx, binding) in self.config.hotkeys.iter().enumerate() {
            hotkey_rows = hotkey_rows.push(
                iced::widget::row![
                    container(text(binding.combo.clone()).size(11).font(bold_font()))
                        .padding(Padding::from([4, 8]))
                        .style(chip_style),
                    text(binding.action.describe()).size(12).width(Length::Fill),
                    button(text("remove").size(10))
                        .padding(Padding::from([3, 8]))
                        .style(danger_button)
                        .on_press(Message::RemoveHotkey(hk_idx)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }

        let status_line = if status.global_hotkey_active {
            "Global hotkeys: active".to_string()
        } else if status.evdev_devices_opened > 0 {
            format!(
                "In-game evdev listener: active on {} device(s)",
                status.evdev_devices_opened
            )
        } else if status.evdev_permission_denied {
            "Hotkeys need the `input` group for in-game use on Wayland".to_string()
        } else {
            "Global hotkeys unavailable; IPC triggers still work".to_string()
        };

        let mut add_hotkey = iced::widget::row![
            text_input("Alt+1", &self.new_hk_combo)
                .on_input(Message::NewHotkeyComboChanged)
                .padding(Padding::from([7, 10]))
                .width(Length::Fixed(110.0)),
            iced::widget::pick_list(
                NewHotkeyKind::ALL,
                Some(self.new_hk_kind),
                Message::NewHotkeyKindSelected
            )
            .padding(Padding::from([7, 10]))
            .width(Length::Fixed(150.0)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        if self.new_hk_kind.needs_arg() {
            add_hotkey = add_hotkey.push(
                text_input("sticker/sound name", &self.new_hk_arg)
                    .on_input(Message::NewHotkeyArgChanged)
                    .padding(Padding::from([7, 10]))
                    .width(Length::Fill),
            );
        }
        add_hotkey = add_hotkey.push(
            button(text("Add hotkey").size(11).color(Color::WHITE))
                .padding(Padding::from([7, 11]))
                .style(primary_button)
                .on_press(Message::AddHotkey),
        );

        content = content.push(card(
            "In-game hotkeys",
            column![
                text(status_line).size(11).style(muted_text),
                hotkey_rows,
                add_hotkey,
                text("Hotkeys work globally on X11/Windows and through evdev on Linux when permitted. CLI: `tailvoice play-sound airhorn`.")
                    .size(10.5)
                    .style(muted_text),
            ]
            .spacing(9),
        ));

        // Data / about
        content = content.push(card(
            "Data & about",
            column![
                text("Chat history is stored as JSONL per squad, media is saved under your local app data folder, and transfers are peer-to-peer over Tailscale.")
                    .size(11.5)
                    .style(muted_text),
                iced::widget::row![
                    button(icon_label(
                        Icon::Folder,
                        "Open data folder",
                        12.0,
                        11.0,
                        IconTint::Base,
                    ))
                    .padding(Padding::from([5, 10]))
                    .style(ghost_button)
                    .on_press(Message::OpenPath(
                        self.paths
                            .config_file
                            .parent()
                            .unwrap_or(Path::new("."))
                            .to_path_buf()
                    )),
                    button(icon_label(
                        Icon::Chat,
                        "Open chat folder",
                        12.0,
                        11.0,
                        IconTint::Base,
                    ))
                    .padding(Padding::from([5, 10]))
                    .style(ghost_button)
                    .on_press(Message::OpenPath(self.paths.chat_dir.clone())),
                    button(icon_label(
                        Icon::Folder,
                        "Open media folder",
                        12.0,
                        11.0,
                        IconTint::Base,
                    ))
                    .padding(Padding::from([5, 10]))
                    .style(ghost_button)
                    .on_press(Message::OpenPath(self.paths.media_dir.clone())),
                    text(format!(
                        "{} sounds · {} stickers",
                        self.sounds.len(),
                        self.stickers.len()
                    ))
                    .size(11)
                    .style(muted_text),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            ]
            .spacing(10),
        ));

        scrollable(content)
            .height(Length::Fill)
            .width(Length::Fill)
            .style(chat_scroll_style)
            .into()
    }
}

const SYSTEM_DEFAULT: &str = "System default";

fn card<'a>(title: &'static str, content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(column![text(title).size(14).font(bold_font()), content.into(),].spacing(12))
        .width(Length::Fill)
        .padding(16)
        .style(card_style)
        .into()
}

fn labeled<'a>(
    label: &'static str,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    iced::widget::row![
        text(label)
            .size(12)
            .style(muted_text)
            .width(Length::Fixed(120.0)),
        container(control).width(Length::Fill),
    ]
    .spacing(10)
    .align_y(Alignment::Center)
    .into()
}

fn slider_row<'a>(
    label: &'static str,
    control: iced::widget::Slider<'a, f32, Message>,
    value: String,
) -> Element<'a, Message> {
    iced::widget::row![
        text(label)
            .size(12)
            .style(muted_text)
            .width(Length::Fixed(140.0)),
        container(control).width(Length::Fill),
        text(value)
            .size(11)
            .style(muted_text)
            .width(Length::Fixed(58.0))
            .align_x(Alignment::End),
    ]
    .spacing(10)
    .align_y(Alignment::Center)
    .into()
}

fn file_card<'a>(name: &str, size: u64, path: PathBuf, is_image: bool) -> Element<'a, Message> {
    let glyph = if is_image { Icon::Image } else { Icon::File };
    container(
        iced::widget::row![
            container(icon(glyph, 20.0, IconTint::Muted))
                .width(Length::Fixed(44.0))
                .height(Length::Fixed(44.0))
                .center_x(Length::Fixed(44.0))
                .center_y(Length::Fixed(44.0))
                .style(|theme| ContainerStyle {
                    background: Some(theme.extended_palette().background.strong.color.into()),
                    border: border::rounded(10),
                    ..ContainerStyle::default()
                }),
            column![
                text(name.to_string()).size(13).font(bold_font()),
                text(format_size(size)).size(10.5).style(muted_text),
            ]
            .spacing(1)
            .width(Length::Fill),
            button(text("Open").size(11))
                .padding(Padding::from([4, 10]))
                .style(ghost_button)
                .on_press(Message::OpenPath(path)),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    )
    .max_width(340)
    .padding(8)
    .style(card_style)
    .into()
}

fn bold_font() -> Font {
    Font {
        weight: Weight::Semibold,
        ..Font::DEFAULT
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn format_age_ms(at_ms: u64) -> String {
    let secs = now_ms().saturating_sub(at_ms) / 1000;
    if secs < 10 {
        "now".into()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else if secs < 604_800 {
        format!("{}d", secs / 86_400)
    } else {
        format!("{}w", secs / 604_800)
    }
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn hex_hash(hash: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in hash {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn parse_hash(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in value.as_bytes().chunks_exact(2).enumerate() {
        let text = std::str::from_utf8(chunk).ok()?;
        out[idx] = u8::from_str_radix(text, 16).ok()?;
    }
    Some(out)
}

fn sender_color(name: &str, is_self: bool) -> Color {
    if is_self {
        return Color::from_rgb8(0x6C, 0x9B, 0xFF);
    }
    const PALETTE: [Color; 7] = [
        Color::from_rgb(0.95, 0.60, 0.76),
        Color::from_rgb(0.65, 0.89, 0.63),
        Color::from_rgb(0.98, 0.80, 0.60),
        Color::from_rgb(0.80, 0.65, 0.97),
        Color::from_rgb(0.58, 0.88, 0.84),
        Color::from_rgb(0.98, 0.70, 0.53),
        Color::from_rgb(0.70, 0.80, 1.0),
    ];
    let hash: usize = name
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_add(b as usize));
    PALETTE[hash % PALETTE.len()]
}

fn muted_text(theme: &Theme) -> TextStyle {
    let text = theme.extended_palette().background.base.text;
    TextStyle {
        color: Some(Color { a: 0.62, ..text }),
    }
}

fn app_background(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.background.base.color.into()),
        text_color: Some(extended.background.base.text),
        ..ContainerStyle::default()
    }
}

fn rail_background(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.background.strongest.color.into()),
        text_color: Some(extended.background.strongest.text),
        ..ContainerStyle::default()
    }
}

fn sidebar_background(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.background.strong.color.into()),
        text_color: Some(extended.background.strong.text),
        ..ContainerStyle::default()
    }
}

fn header_style(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.background.base.color.into()),
        text_color: Some(extended.background.base.text),
        border: Border {
            color: extended.background.strong.color,
            width: 1.0,
            radius: 0.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.12),
            offset: iced::Vector::new(0.0, 1.0),
            blur_radius: 4.0,
        },
        ..ContainerStyle::default()
    }
}

fn chat_scroll_style(theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    let extended = theme.extended_palette();
    let scrollbar = match status {
        scrollable::Status::Hovered { .. } | scrollable::Status::Dragged { .. } => {
            extended.background.neutral.color
        }
        _ => extended.background.strong.color,
    };
    scrollable::Style {
        container: ContainerStyle::default(),
        vertical_rail: scrollable::Rail {
            background: None,
            border: Border::default(),
            scroller: scrollable::Scroller {
                background: scrollbar.scale_alpha(0.75).into(),
                border: border::rounded(4),
            },
        },
        horizontal_rail: scrollable::Rail {
            background: None,
            border: Border::default(),
            scroller: scrollable::Scroller {
                background: scrollbar.scale_alpha(0.5).into(),
                border: border::rounded(4),
            },
        },
        gap: None,
        auto_scroll: scrollable::AutoScroll {
            background: extended.background.strong.color.into(),
            border: border::rounded(4),
            shadow: Shadow::default(),
            icon: extended.background.base.text,
        },
    }
}

fn card_style(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.background.weak.color.into()),
        text_color: Some(extended.background.weak.text),
        border: Border {
            color: extended.background.neutral.color,
            width: 1.0,
            radius: 12.0.into(),
        },
        ..ContainerStyle::default()
    }
}

fn flat_row_style(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.background.weakest.color.into()),
        text_color: Some(extended.background.weakest.text),
        border: border::rounded(8),
        ..ContainerStyle::default()
    }
}

fn divider_style(theme: &Theme) -> ContainerStyle {
    ContainerStyle {
        background: Some(theme.extended_palette().background.strong.color.into()),
        ..ContainerStyle::default()
    }
}

fn tooltip_style(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.background.strongest.color.into()),
        text_color: Some(extended.background.strongest.text),
        border: border::rounded(6),
        ..ContainerStyle::default()
    }
}

fn danger_panel_style(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.danger.weak.color.into()),
        text_color: Some(extended.danger.weak.text),
        border: Border {
            color: extended.danger.base.color,
            width: 1.0,
            radius: 10.0.into(),
        },
        ..ContainerStyle::default()
    }
}

fn composer_style(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.background.weak.color.into()),
        text_color: Some(extended.background.weak.text),
        border: Border {
            color: extended.background.neutral.color,
            width: 1.0,
            radius: 14.0.into(),
        },
        ..ContainerStyle::default()
    }
}

fn chip_style(theme: &Theme) -> ContainerStyle {
    let extended = theme.extended_palette();
    ContainerStyle {
        background: Some(extended.background.strong.color.into()),
        text_color: Some(extended.background.strong.text),
        border: border::rounded(5),
        ..ContainerStyle::default()
    }
}

fn blank_button(_theme: &Theme, _status: ButtonStatus) -> iced::widget::button::Style {
    iced::widget::button::Style {
        background: None,
        text_color: Color::WHITE,
        border: Border::default(),
        shadow: Shadow::default(),
        snap: false,
    }
}

fn nav_button(active: bool) -> impl Fn(&Theme, ButtonStatus) -> iced::widget::button::Style {
    move |theme, status| {
        let extended = theme.extended_palette();
        let background = if active {
            Some(extended.primary.weak.color.into())
        } else {
            match status {
                ButtonStatus::Hovered => Some(extended.background.weak.color.into()),
                _ => None,
            }
        };
        iced::widget::button::Style {
            background,
            text_color: if active {
                extended.primary.weak.text
            } else {
                extended.background.base.text
            },
            border: if active {
                Border {
                    color: extended.primary.base.color,
                    width: 1.0,
                    radius: 7.0.into(),
                }
            } else {
                border::rounded(7)
            },
            shadow: Shadow::default(),
            snap: false,
        }
    }
}

fn ghost_button(theme: &Theme, status: ButtonStatus) -> iced::widget::button::Style {
    let extended = theme.extended_palette();
    let background = match status {
        ButtonStatus::Hovered => Some(extended.background.strong.color.into()),
        ButtonStatus::Pressed => Some(extended.background.neutral.color.into()),
        _ => None,
    };
    iced::widget::button::Style {
        background,
        text_color: extended.background.base.text,
        border: border::rounded(8),
        shadow: Shadow::default(),
        snap: false,
    }
}

fn primary_button(theme: &Theme, status: ButtonStatus) -> iced::widget::button::Style {
    let extended = theme.extended_palette();
    let base = extended.primary.base.color;
    let background = match status {
        ButtonStatus::Hovered => Some(lighten(base, 0.06).into()),
        ButtonStatus::Pressed => Some(lighten(base, -0.05).into()),
        _ => Some(base.into()),
    };
    iced::widget::button::Style {
        background,
        text_color: Color::WHITE,
        border: border::rounded(8),
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.18),
            offset: iced::Vector::new(0.0, 1.0),
            blur_radius: 3.0,
        },
        snap: false,
    }
}

fn danger_button(theme: &Theme, status: ButtonStatus) -> iced::widget::button::Style {
    let extended = theme.extended_palette();
    let background = match status {
        ButtonStatus::Hovered => Some(extended.danger.base.color.into()),
        ButtonStatus::Pressed => Some(extended.danger.strong.color.into()),
        _ => Some(extended.danger.weak.color.into()),
    };
    iced::widget::button::Style {
        background,
        text_color: extended.danger.weak.text,
        border: border::rounded(7),
        shadow: Shadow::default(),
        snap: false,
    }
}

fn sound_button(theme: &Theme, status: ButtonStatus) -> iced::widget::button::Style {
    let extended = theme.extended_palette();
    let background = match status {
        ButtonStatus::Hovered => Some(extended.background.weak.color.into()),
        ButtonStatus::Pressed => Some(extended.primary.weak.color.into()),
        _ => None,
    };
    iced::widget::button::Style {
        background,
        text_color: extended.background.base.text,
        border: border::rounded(10),
        shadow: Shadow::default(),
        snap: false,
    }
}

fn sticker_button(theme: &Theme, status: ButtonStatus) -> iced::widget::button::Style {
    let extended = theme.extended_palette();
    let background = match status {
        ButtonStatus::Hovered => Some(extended.background.weak.color.into()),
        ButtonStatus::Pressed => Some(extended.background.neutral.color.into()),
        _ => None,
    };
    iced::widget::button::Style {
        background,
        text_color: extended.background.base.text,
        border: border::rounded(8),
        shadow: Shadow::default(),
        snap: false,
    }
}

fn lighten(color: Color, amount: f32) -> Color {
    Color {
        r: (color.r + amount).clamp(0.0, 1.0),
        g: (color.g + amount).clamp(0.0, 1.0),
        b: (color.b + amount).clamp(0.0, 1.0),
        a: color.a,
    }
}
