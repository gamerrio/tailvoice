use crate::audio::{list_input_devices, list_output_devices, AudioEngine, AudioSettings};
use crate::config::{
    make_badge, AppConfig, AppPaths, HotkeyAction, HotkeyBinding, OverlayCorner, PeerGroup,
    SavedPeer,
};
use crate::ipc::{AppCommand, HotkeyController};
use crate::media::{DecodedSticker, MediaLibrary, SoundEntry, StickerEntry};
use crate::net::{NetCommand, NetworkHandle, PeerInfo, ReceivedChatEvent, ReceivedStickerEvent};
use crate::overlay::viewport::render_viewport_overlay;
use crate::overlay::{OverlaySettings, OverlayShared};
use crossbeam_channel::Receiver;
use eframe::egui;
use egui::{
    Color32, ColorImage, CornerRadius, RichText, Stroke, TextureHandle, TextureOptions, Vec2,
    ViewportBuilder, ViewportId,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Chat,
    Soundboard,
    Stickers,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatDrawer {
    None,
    Stickers,
    Sounds,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NewHotkeyKind {
    SendSticker,
    PlaySound,
    StopSounds,
    ToggleMute,
    ToggleDeafen,
    ToggleQuickBar,
}

#[derive(Clone)]
enum ChatBody {
    Text(String),
    Sticker(DecodedSticker),
    System(String),
}

#[derive(Clone)]
struct ChatItem {
    sender: String,
    is_self: bool,
    body: ChatBody,
    at: Instant,
}

pub struct TailVoiceApp {
    paths: AppPaths,
    config: AppConfig,
    audio_engine: AudioEngine,
    net: NetworkHandle,
    media: Arc<MediaLibrary>,
    overlay: Arc<OverlayShared>,
    hotkey_ctrl: HotkeyController,

    cmd_rx: Receiver<AppCommand>,
    sticker_rx: Receiver<ReceivedStickerEvent>,
    chat_rx: Receiver<ReceivedChatEvent>,

    view: View,
    joined_group_idx: Option<usize>,

    // Chat state
    chat_log: Vec<ChatItem>,
    chat_input: String,
    chat_unread: usize,
    chat_drawer: ChatDrawer,
    scroll_chat_to_bottom: bool,

    // Group & member inputs
    new_group_open: bool,
    new_group_name: String,
    add_member_open: bool,
    member_addr_input: String,
    member_name_input: String,

    sound_search: String,
    sticker_search: String,
    status_msg: Option<String>,

    sounds: Vec<SoundEntry>,
    stickers: Vec<StickerEntry>,
    input_devices: Vec<String>,
    output_devices: Vec<String>,

    sticker_thumbs: HashMap<PathBuf, TextureHandle>,
    chat_sticker_textures: HashMap<[u8; 32], TextureHandle>,
    overlay_tex_cache: HashMap<([u8; 32], usize), TextureHandle>,

    new_hk_combo: String,
    new_hk_kind: NewHotkeyKind,
    new_hk_arg: String,

    quick_bar_open: bool,
    quick_bar_query: String,
}

impl TailVoiceApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        paths: AppPaths,
        config: AppConfig,
        audio_engine: AudioEngine,
        net: NetworkHandle,
        media: Arc<MediaLibrary>,
        overlay: Arc<OverlayShared>,
        hotkey_ctrl: HotkeyController,
        cmd_rx: Receiver<AppCommand>,
        sticker_rx: Receiver<ReceivedStickerEvent>,
        chat_rx: Receiver<ReceivedChatEvent>,
    ) -> Self {
        configure_discord_theme(&cc.egui_ctx);
        let sounds = media.scan_sounds();
        let stickers = media.scan_stickers();
        let input_devices = list_input_devices();
        let output_devices = list_output_devices();
        let joined_group_idx = if config.auto_join_group && !config.groups.is_empty() {
            Some(config.selected_group.min(config.groups.len() - 1))
        } else {
            None
        };

        let welcome_group = config
            .groups
            .get(config.selected_group)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "Main Squad".into());

        Self {
            paths,
            config,
            audio_engine,
            net,
            media,
            overlay,
            hotkey_ctrl,
            cmd_rx,
            sticker_rx,
            chat_rx,
            view: View::Chat,
            joined_group_idx,
            chat_log: vec![ChatItem {
                sender: "System".into(),
                is_self: false,
                body: ChatBody::System(format!(
                    "Welcome to {welcome_group}. Add friends' Tailscale IPs once to your group — click any squad to reconnect in 1 click."
                )),
                at: Instant::now(),
            }],
            chat_input: String::new(),
            chat_unread: 0,
            chat_drawer: ChatDrawer::None,
            scroll_chat_to_bottom: true,
            new_group_open: false,
            new_group_name: String::new(),
            add_member_open: false,
            member_addr_input: String::new(),
            member_name_input: String::new(),
            sound_search: String::new(),
            sticker_search: String::new(),
            status_msg: None,
            sounds,
            stickers,
            input_devices,
            output_devices,
            sticker_thumbs: HashMap::new(),
            chat_sticker_textures: HashMap::new(),
            overlay_tex_cache: HashMap::new(),
            new_hk_combo: "Alt+1".into(),
            new_hk_kind: NewHotkeyKind::SendSticker,
            new_hk_arg: String::new(),
            quick_bar_open: false,
            quick_bar_query: String::new(),
        }
    }

    fn save_config(&self) {
        let _ = self.paths.save_config(&self.config);
    }

    fn active_group_idx(&self) -> usize {
        self.config
            .selected_group
            .min(self.config.groups.len().saturating_sub(1))
    }

    fn join_group(&mut self, idx: usize) {
        if let Some(group) = self.config.groups.get(idx) {
            self.config.selected_group = idx;
            self.joined_group_idx = Some(idx);
            let addrs: Vec<String> = group.members.iter().map(|m| m.addr.clone()).collect();
            let _ = self.net.cmd_tx.send(NetCommand::SwitchGroupPeers(addrs));
            self.push_chat(ChatItem {
                sender: "System".into(),
                is_self: false,
                body: ChatBody::System(format!("Joined group: {}", group.name)),
                at: Instant::now(),
            });
            self.save_config();
        }
    }

    fn leave_voice_group(&mut self) {
        self.joined_group_idx = None;
        let _ = self.net.cmd_tx.send(NetCommand::DisconnectAll);
        self.push_chat(ChatItem {
            sender: "System".into(),
            is_self: false,
            body: ChatBody::System("Disconnected from squad voice.".into()),
            at: Instant::now(),
        });
    }

    fn push_chat(&mut self, item: ChatItem) {
        self.chat_log.push(item);
        if self.chat_log.len() > 300 {
            self.chat_log.remove(0);
        }
        self.scroll_chat_to_bottom = true;
        if self.view != View::Chat {
            self.chat_unread += 1;
        }
    }

    fn send_chat_message(&mut self) {
        let txt = self.chat_input.trim().to_string();
        if txt.is_empty() {
            return;
        }
        self.chat_input.clear();
        let _ = self.net.cmd_tx.send(NetCommand::SendChat(txt.clone()));
        self.push_chat(ChatItem {
            sender: self.config.display_name.clone(),
            is_self: true,
            body: ChatBody::Text(txt),
            at: Instant::now(),
        });
    }

    fn sync_audio_settings(&self) {
        let mut s = self.audio_engine.shared.settings.lock().unwrap();
        *s = AudioSettings {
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

    fn play_sound_entry(&mut self, entry: &SoundEntry) {
        match self.media.load_sound_pcm(&entry.path) {
            Ok(pcm) => {
                self.audio_engine.shared.play_sound_clip(pcm);
                self.status_msg = Some(format!("Playing soundboard: {}", entry.name));
            }
            Err(e) => {
                self.status_msg = Some(format!("Sound error ({}): {e}", entry.name));
            }
        }
    }

    fn send_sticker_entry(&mut self, entry: &StickerEntry) {
        match self.media.load_sticker(entry) {
            Ok(decoded) => {
                if self.config.show_own_stickers_in_overlay {
                    self.overlay
                        .push_sticker(self.config.display_name.clone(), decoded.clone());
                }
                self.push_chat(ChatItem {
                    sender: self.config.display_name.clone(),
                    is_self: true,
                    body: ChatBody::Sticker(decoded.clone()),
                    at: Instant::now(),
                });
                let _ = self.net.cmd_tx.send(NetCommand::BroadcastSticker(decoded));
                self.status_msg = Some(format!("Sent sticker: {}", entry.name));
            }
            Err(e) => {
                self.status_msg = Some(format!("Sticker error ({}): {e}", entry.name));
            }
        }
    }

    fn process_events(&mut self) {
        while let Ok(ev) = self.sticker_rx.try_recv() {
            self.overlay
                .push_sticker(ev.sender_name.clone(), ev.sticker.clone());
            self.push_chat(ChatItem {
                sender: ev.sender_name,
                is_self: false,
                body: ChatBody::Sticker(ev.sticker),
                at: Instant::now(),
            });
        }

        while let Ok(ev) = self.chat_rx.try_recv() {
            self.push_chat(ChatItem {
                sender: ev.sender_name,
                is_self: false,
                body: ChatBody::Text(ev.text),
                at: Instant::now(),
            });
        }

        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                AppCommand::SendSticker(query) => {
                    if let Some(entry) = self.media.find_sticker(&query) {
                        self.send_sticker_entry(&entry);
                    } else {
                        self.status_msg = Some(format!("Sticker not found: {query}"));
                    }
                }
                AppCommand::PlaySound(query) => {
                    if let Some(entry) = self.media.find_sound(&query) {
                        self.play_sound_entry(&entry);
                    } else {
                        self.status_msg = Some(format!("Sound not found: {query}"));
                    }
                }
                AppCommand::StopSounds => {
                    self.audio_engine.shared.stop_all_sounds();
                    self.status_msg = Some("Stopped all soundboard clips".into());
                }
                AppCommand::ToggleMute => {
                    let prev = self.audio_engine.shared.muted.load(Ordering::Relaxed);
                    self.audio_engine.shared.muted.store(!prev, Ordering::Relaxed);
                }
                AppCommand::ToggleDeafen => {
                    let prev = self.audio_engine.shared.deafened.load(Ordering::Relaxed);
                    self.audio_engine
                        .shared
                        .deafened
                        .store(!prev, Ordering::Relaxed);
                }
                AppCommand::ToggleQuickBar => {
                    self.quick_bar_open = !self.quick_bar_open;
                    self.quick_bar_query.clear();
                }
            }
        }
    }

    fn render_group_rail(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(8.0);
            let sel = self.active_group_idx();
            let mut clicked_group: Option<usize> = None;

            for (idx, g) in self.config.groups.iter().enumerate() {
                let is_selected = idx == sel;
                let is_joined = self.joined_group_idx == Some(idx);

                let bg = if is_selected {
                    Color32::from_rgb(88, 101, 242)
                } else if is_joined {
                    Color32::from_rgb(45, 110, 78)
                } else {
                    Color32::from_rgb(43, 45, 49)
                };
                let rounding = if is_selected { 14.0 } else { 22.0 };

                ui.horizontal(|ui| {
                    // Left pill indicator
                    let (ind_rect, _) = ui.allocate_exact_size(Vec2::new(4.0, 42.0), egui::Sense::hover());
                    if is_selected {
                        ui.painter().rect_filled(
                            egui::Rect::from_center_size(ind_rect.center(), Vec2::new(4.0, 28.0)),
                            2.0,
                            Color32::WHITE,
                        );
                    } else if is_joined {
                        ui.painter().rect_filled(
                            egui::Rect::from_center_size(ind_rect.center(), Vec2::new(4.0, 12.0)),
                            2.0,
                            Color32::from_rgb(67, 181, 129),
                        );
                    }

                    let btn = egui::Button::new(
                        RichText::new(&g.badge).strong().size(14.0).color(Color32::WHITE),
                    )
                    .fill(bg)
                    .corner_radius(CornerRadius::same(rounding as u8))
                    .min_size(Vec2::new(42.0, 42.0));

                    let resp = ui
                        .add(btn)
                        .on_hover_text(format!("{} ({} members)", g.name, g.members.len()));
                    if resp.clicked() {
                        clicked_group = Some(idx);
                    }
                });
                ui.add_space(6.0);
            }

            if let Some(idx) = clicked_group {
                if self.joined_group_idx == Some(idx) {
                    self.config.selected_group = idx;
                    self.save_config();
                } else {
                    self.join_group(idx);
                }
            }

            ui.add_space(4.0);
            let add_btn = egui::Button::new(
                RichText::new("+").size(20.0).color(Color32::from_rgb(67, 181, 129)),
            )
            .fill(Color32::from_rgb(43, 45, 49))
            .corner_radius(CornerRadius::same(22))
            .min_size(Vec2::new(42.0, 42.0));
            if ui.add(add_btn).on_hover_text("Create New Group").clicked() {
                self.new_group_open = !self.new_group_open;
                self.new_group_name.clear();
            }
        });
    }

    fn render_channel_sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let g_idx = self.active_group_idx();
        let group_name = self
            .config
            .groups
            .get(g_idx)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "Squad".into());
        let is_joined = self.joined_group_idx == Some(g_idx);

        // Top Group Header
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(10, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&group_name).strong().size(15.0).color(Color32::WHITE));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if is_joined {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Leave").small())
                                        .fill(Color32::from_rgb(125, 44, 48)),
                                )
                                .clicked()
                            {
                                self.leave_voice_group();
                            }
                        } else if ui
                            .add(
                                egui::Button::new(RichText::new("Join").small())
                                    .fill(Color32::from_rgb(45, 125, 70)),
                            )
                            .clicked()
                        {
                            self.join_group(g_idx);
                        }
                    });
                });
            });
        ui.separator();

        // Create New Group inline box
        if self.new_group_open {
            egui::Frame::NONE
                .fill(Color32::from_rgb(30, 31, 34))
                .inner_margin(8.0)
                .corner_radius(6.0)
                .show(ui, |ui| {
                    ui.label(RichText::new("New Squad Group").small().strong());
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_group_name)
                            .hint_text("e.g. Finals Squad")
                            .desired_width(ui.available_width()),
                    );
                    ui.horizontal(|ui| {
                        if ui.small_button("Create").clicked() && !self.new_group_name.trim().is_empty() {
                            let name = self.new_group_name.trim().to_string();
                            self.config.groups.push(PeerGroup::new(name, Vec::new()));
                            let new_idx = self.config.groups.len() - 1;
                            self.new_group_open = false;
                            self.join_group(new_idx);
                        }
                        if ui.small_button("Cancel").clicked() {
                            self.new_group_open = false;
                        }
                    });
                });
            ui.add_space(4.0);
        }

        // Views / Channels list
        egui::ScrollArea::vertical()
            .id_salt("sidebar_scroll")
            .max_height(ui.available_height() - 108.0)
            .show(ui, |ui| {
                ui.label(RichText::new("  CHANNELS").small().strong().color(Color32::from_rgb(148, 155, 164)));
                ui.add_space(2.0);

                let chat_label = if self.chat_unread > 0 {
                    format!("# squad-chat  ({})", self.chat_unread)
                } else {
                    "# squad-chat".into()
                };
                if channel_item(ui, &chat_label, self.view == View::Chat, self.chat_unread > 0) {
                    self.view = View::Chat;
                    self.chat_unread = 0;
                    self.scroll_chat_to_bottom = true;
                }
                if channel_item(
                    ui,
                    &format!("🔊 soundboard ({})", self.sounds.len()),
                    self.view == View::Soundboard,
                    false,
                ) {
                    self.view = View::Soundboard;
                }
                if channel_item(
                    ui,
                    &format!("🖼 stickers ({})", self.stickers.len()),
                    self.view == View::Stickers,
                    false,
                ) {
                    self.view = View::Stickers;
                }
                if channel_item(ui, "⚙ settings & hotkeys", self.view == View::Settings, false) {
                    self.view = View::Settings;
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("  SQUAD MEMBERS")
                            .small()
                            .strong()
                            .color(Color32::from_rgb(148, 155, 164)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("+ Add IP").clicked() {
                            self.add_member_open = !self.add_member_open;
                        }
                    });
                });

                if self.add_member_open {
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(30, 31, 34))
                        .inner_margin(6.0)
                        .corner_radius(6.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.member_addr_input)
                                    .hint_text("100.x.y.z or host:47777")
                                    .desired_width(ui.available_width()),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut self.member_name_input)
                                    .hint_text("Friend name (optional)")
                                    .desired_width(ui.available_width()),
                            );
                            ui.horizontal(|ui| {
                                if ui.small_button("Add & Connect").clicked() {
                                    let addr = self.member_addr_input.trim().to_string();
                                    if !addr.is_empty() {
                                        let label = if self.member_name_input.trim().is_empty() {
                                            addr.clone()
                                        } else {
                                            self.member_name_input.trim().to_string()
                                        };
                                        if let Some(g) = self.config.groups.get_mut(g_idx) {
                                            if !g.members.iter().any(|m| m.addr == addr) {
                                                g.members.push(SavedPeer {
                                                    name: label,
                                                    addr: addr.clone(),
                                                });
                                            }
                                        }
                                        let _ = self.net.cmd_tx.send(NetCommand::ConnectPeer {
                                            addr_str: addr,
                                            manual: true,
                                        });
                                        self.joined_group_idx = Some(g_idx);
                                        self.member_addr_input.clear();
                                        self.member_name_input.clear();
                                        self.add_member_open = false;
                                        self.save_config();
                                    }
                                }
                                if ui.small_button("Cancel").clicked() {
                                    self.add_member_open = false;
                                }
                            });
                        });
                }

                // Live connected / mesh peers
                let peers = self.net.peers_snapshot.lock().unwrap().clone();
                let saved_addrs: Vec<String> = self
                    .config
                    .groups
                    .get(g_idx)
                    .map(|g| g.members.iter().map(|m| m.addr.clone()).collect())
                    .unwrap_or_default();

                if peers.is_empty() && saved_addrs.is_empty() {
                    ui.label(RichText::new("  No friends in group yet.").weak().small());
                }

                for peer in &peers {
                    self.render_sidebar_peer(ui, peer, g_idx);
                }

                // Also list offline saved group members not yet active in peers_snapshot
                if let Some(group) = self.config.groups.get(g_idx) {
                    let members = group.members.clone();
                    for m in members {
                        let already_shown = peers.iter().any(|p| {
                            p.addr.to_string() == m.addr
                                || p.addr.ip().to_string() == m.addr
                        });
                        if !already_shown {
                            ui.horizontal(|ui| {
                                ui.colored_label(Color32::from_rgb(100, 105, 115), "  ○");
                                ui.label(RichText::new(&m.name).weak().small());
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("×").on_hover_text("Remove from group").clicked() {
                                        if let Some(g) = self.config.groups.get_mut(g_idx) {
                                            g.members.retain(|x| x.addr != m.addr);
                                            self.save_config();
                                        }
                                    }
                                    if ui.small_button("Ping").clicked() {
                                        let _ = self.net.cmd_tx.send(NetCommand::ConnectPeer {
                                            addr_str: m.addr.clone(),
                                            manual: true,
                                        });
                                    }
                                });
                            });
                        }
                    }
                }
            });

        // Bottom User Dock (Discord-style)
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            egui::Frame::NONE
                .fill(Color32::from_rgb(35, 36, 40))
                .inner_margin(8.0)
                .show(ui, |ui| {
                    // Mic VU line
                    let level = self.audio_engine.shared.mic_level();
                    let tx = self.audio_engine.shared.mic_transmitting.load(Ordering::Relaxed);
                    let frac = (level * 5.0).clamp(0.0, 1.0);
                    let (vu_rect, _) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), 3.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(vu_rect, 2.0, Color32::from_rgb(24, 25, 28));
                    ui.painter().rect_filled(
                        egui::Rect::from_min_size(
                            vu_rect.min,
                            Vec2::new(vu_rect.width() * frac, 3.0),
                        ),
                        2.0,
                        if tx {
                            Color32::from_rgb(67, 181, 129)
                        } else {
                            Color32::from_rgb(90, 96, 110)
                        },
                    );
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        let initial = self
                            .config
                            .display_name
                            .chars()
                            .next()
                            .unwrap_or('P')
                            .to_ascii_uppercase()
                            .to_string();
                        let avatar_color = if tx {
                            Color32::from_rgb(67, 181, 129)
                        } else {
                            Color32::from_rgb(88, 101, 242)
                        };
                        ui.add(
                            egui::Button::new(RichText::new(initial).strong().color(Color32::WHITE))
                                .fill(avatar_color)
                                .corner_radius(CornerRadius::same(16))
                                .min_size(Vec2::new(30.0, 30.0)),
                        );

                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(&self.config.display_name)
                                    .strong()
                                    .size(13.0)
                                    .color(Color32::WHITE),
                            );
                            let my_addr = match &self.net.tailscale_ip {
                                Some(ip) => format!("{ip}:{}", self.net.bound_port),
                                None => format!("0.0.0.0:{}", self.net.bound_port),
                            };
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(&my_addr)
                                            .monospace()
                                            .size(10.0)
                                            .color(Color32::from_rgb(160, 175, 195)),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text("Click to copy your Tailscale address")
                                .clicked()
                            {
                                ctx.copy_text(my_addr);
                                self.status_msg = Some("Copied your Tailscale address".into());
                            }
                        });
                    });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let muted = self.audio_engine.shared.muted.load(Ordering::Relaxed);
                        if ui
                            .add(
                                egui::Button::new(if muted { "🔇" } else { "🎙" })
                                    .fill(if muted {
                                        Color32::from_rgb(160, 50, 55)
                                    } else {
                                        Color32::from_rgb(49, 51, 56)
                                    })
                                    .min_size(Vec2::new(36.0, 26.0)),
                            )
                            .on_hover_text("Toggle Mic Mute")
                            .clicked()
                        {
                            self.audio_engine.shared.muted.store(!muted, Ordering::Relaxed);
                        }

                        let deaf = self.audio_engine.shared.deafened.load(Ordering::Relaxed);
                        if ui
                            .add(
                                egui::Button::new(if deaf { "🔕" } else { "🎧" })
                                    .fill(if deaf {
                                        Color32::from_rgb(160, 50, 55)
                                    } else {
                                        Color32::from_rgb(49, 51, 56)
                                    })
                                    .min_size(Vec2::new(36.0, 26.0)),
                            )
                            .on_hover_text("Toggle Deafen")
                            .clicked()
                        {
                            self.audio_engine.shared.deafened.store(!deaf, Ordering::Relaxed);
                        }

                        let sb_cnt = self.audio_engine.shared.active_sound_count();
                        if sb_cnt > 0
                            && ui
                                .add(
                                    egui::Button::new(format!("⏹{sb_cnt}"))
                                        .fill(Color32::from_rgb(180, 90, 35))
                                        .min_size(Vec2::new(38.0, 26.0)),
                                )
                                .on_hover_text("Stop All Soundboard Clips")
                                .clicked()
                        {
                            self.audio_engine.shared.stop_all_sounds();
                        }

                        if ui
                            .add(
                                egui::Button::new("⚡")
                                    .fill(Color32::from_rgb(49, 51, 56))
                                    .min_size(Vec2::new(34.0, 26.0)),
                            )
                            .on_hover_text("Toggle Quick In-Game Bar")
                            .clicked()
                        {
                            self.quick_bar_open = !self.quick_bar_open;
                        }
                    });
                });
        });
    }

    fn render_sidebar_peer(&mut self, ui: &mut egui::Ui, peer: &PeerInfo, group_idx: usize) {
        let speaking = self.audio_engine.shared.is_peer_speaking(&peer.addr);
        let sbing = self.audio_engine.shared.is_peer_soundboarding(&peer.addr);
        let (mut vol, mut muted, mut sb_muted) = {
            let map = self.audio_engine.shared.peers.lock().unwrap();
            map.get(&peer.addr)
                .map(|p| (p.voice_volume, p.muted, p.soundboard_muted))
                .unwrap_or((1.0, false, false))
        };

        let frame_stroke = if speaking {
            Stroke::new(1.5_f32, Color32::from_rgb(67, 181, 129))
        } else {
            Stroke::NONE
        };

        egui::Frame::NONE
            .fill(Color32::from_rgb(46, 48, 54))
            .stroke(frame_stroke)
            .corner_radius(6.0)
            .inner_margin(6.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let dot = if peer.connected {
                        if speaking {
                            Color32::from_rgb(67, 181, 129)
                        } else {
                            Color32::from_rgb(88, 165, 255)
                        }
                    } else {
                        Color32::from_rgb(220, 170, 70)
                    };
                    ui.colored_label(dot, "●");
                    ui.label(RichText::new(&peer.name).strong().size(12.5).color(Color32::WHITE));
                    if sbing {
                        ui.colored_label(Color32::GOLD, "♪");
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").on_hover_text("Disconnect peer").clicked() {
                            let _ = self
                                .net
                                .cmd_tx
                                .send(NetCommand::RemovePeer { addr: peer.addr });
                        }
                        let addr_s = peer.addr.to_string();
                        let in_group = self
                            .config
                            .groups
                            .get(group_idx)
                            .map(|g| g.members.iter().any(|m| m.addr == addr_s))
                            .unwrap_or(false);
                        if !in_group
                            && ui
                                .small_button("+Save")
                                .on_hover_text("Save gossiped peer into this group")
                                .clicked()
                        {
                            if let Some(g) = self.config.groups.get_mut(group_idx) {
                                g.members.push(SavedPeer {
                                    name: peer.name.clone(),
                                    addr: addr_s,
                                });
                                self.save_config();
                            }
                        }
                    });
                });

                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Slider::new(&mut vol, 0.0..=2.0).show_value(false))
                        .changed()
                    {
                        self.audio_engine.shared.set_peer_volume(peer.addr, vol);
                    }
                    if ui.selectable_label(muted, "🔇").on_hover_text("Mute voice").clicked() {
                        muted = !muted;
                        self.audio_engine.shared.set_peer_muted(peer.addr, muted);
                    }
                    if ui
                        .selectable_label(sb_muted, "♪×")
                        .on_hover_text("Mute their soundboard")
                        .clicked()
                    {
                        sb_muted = !sb_muted;
                        self.audio_engine
                            .shared
                            .set_peer_soundboard_muted(peer.addr, sb_muted);
                    }
                });
            });
        ui.add_space(4.0);
    }

    fn render_chat_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let g_name = self
            .config
            .groups
            .get(self.active_group_idx())
            .map(|g| g.name.as_str())
            .unwrap_or("Squad");

        // Channel top bar
        ui.horizontal(|ui| {
            ui.label(RichText::new("# squad-chat").strong().size(16.0).color(Color32::WHITE));
            ui.separator();
            ui.label(RichText::new(g_name).weak());
            if let Some(err) = &self.net.bind_error {
                ui.colored_label(Color32::RED, err);
            }
        });
        ui.separator();

        // Bottom composer + optional quick sticker/sound drawer
        egui::TopBottomPanel::bottom("chat_composer")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(8, 8)))
            .show_inside(ui, |ui| {
                if self.chat_drawer == ChatDrawer::Stickers {
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(35, 36, 40))
                        .corner_radius(8.0)
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Quick Send Sticker").strong().small());
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("Close").clicked() {
                                        self.chat_drawer = ChatDrawer::None;
                                    }
                                });
                            });
                            let list = self.stickers.clone();
                            let mut picked: Option<StickerEntry> = None;
                            egui::ScrollArea::horizontal().max_height(88.0).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    for st in &list {
                                        if let Some(tex) = self.get_or_load_thumb(st, ctx) {
                                            if ui
                                                .add(egui::ImageButton::new(
                                                    egui::Image::new(&tex)
                                                        .fit_to_exact_size(Vec2::new(64.0, 64.0)),
                                                ))
                                                .on_hover_text(&st.name)
                                                .clicked()
                                            {
                                                picked = Some(st.clone());
                                            }
                                        } else if ui.button(&st.name).clicked() {
                                            picked = Some(st.clone());
                                        }
                                    }
                                    if list.is_empty() {
                                        ui.label(RichText::new("No stickers yet — add some in the Stickers tab.").weak());
                                    }
                                });
                            });
                            if let Some(st) = picked {
                                self.send_sticker_entry(&st);
                            }
                        });
                    ui.add_space(6.0);
                } else if self.chat_drawer == ChatDrawer::Sounds {
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(35, 36, 40))
                        .corner_radius(8.0)
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Quick Soundboard").strong().small());
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("Close").clicked() {
                                        self.chat_drawer = ChatDrawer::None;
                                    }
                                });
                            });
                            let list = self.sounds.clone();
                            let mut picked: Option<SoundEntry> = None;
                            egui::ScrollArea::vertical().max_height(100.0).show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    for s in &list {
                                        if ui.button(format!("🔊 {}", s.name)).clicked() {
                                            picked = Some(s.clone());
                                        }
                                    }
                                    if list.is_empty() {
                                        ui.label(RichText::new("No sounds yet — add some in the Soundboard tab.").weak());
                                    }
                                });
                            });
                            if let Some(s) = picked {
                                self.play_sound_entry(&s);
                            }
                        });
                    ui.add_space(6.0);
                }

                egui::Frame::NONE
                    .fill(Color32::from_rgb(56, 58, 64))
                    .corner_radius(8.0)
                    .inner_margin(6.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(self.chat_drawer == ChatDrawer::Stickers, "🖼")
                                .on_hover_text("Send Sticker")
                                .clicked()
                            {
                                self.chat_drawer = if self.chat_drawer == ChatDrawer::Stickers {
                                    ChatDrawer::None
                                } else {
                                    ChatDrawer::Stickers
                                };
                            }
                            if ui
                                .selectable_label(self.chat_drawer == ChatDrawer::Sounds, "🔊")
                                .on_hover_text("Play Soundboard")
                                .clicked()
                            {
                                self.chat_drawer = if self.chat_drawer == ChatDrawer::Sounds {
                                    ChatDrawer::None
                                } else {
                                    ChatDrawer::Sounds
                                };
                            }

                            let send_w = 58.0;
                            let input_w = (ui.available_width() - send_w - 8.0).max(120.0);
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.chat_input)
                                    .hint_text("Message #squad-chat...")
                                    .frame(false)
                                    .desired_width(input_w),
                            );
                            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if ui
                                .add(
                                    egui::Button::new("Send")
                                        .fill(Color32::from_rgb(88, 101, 242)),
                                )
                                .clicked()
                                || enter
                            {
                                self.send_chat_message();
                                resp.request_focus();
                            }
                        });
                    });
            });

        // Message timeline
        let items = self.chat_log.clone();
        let scroll = egui::ScrollArea::vertical()
            .id_salt("chat_feed")
            .auto_shrink([false, false]);
        scroll.show(ui, |ui| {
            for item in &items {
                let age = format_age(item.at);
                match &item.body {
                    ChatBody::System(msg) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("•").color(Color32::from_rgb(88, 101, 242)));
                            ui.label(RichText::new(msg).italics().weak().small());
                        });
                    }
                    ChatBody::Text(txt) => {
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            let name_color = sender_color(&item.sender, item.is_self);
                            ui.label(RichText::new(&item.sender).strong().color(name_color));
                            ui.label(RichText::new(age).small().weak());
                        });
                        ui.label(RichText::new(txt).color(Color32::from_rgb(225, 228, 234)));
                    }
                    ChatBody::Sticker(st) => {
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            let name_color = sender_color(&item.sender, item.is_self);
                            ui.label(RichText::new(&item.sender).strong().color(name_color));
                            ui.label(RichText::new(age).small().weak());
                            ui.label(RichText::new(format!("sent sticker :{}", st.label)).small().weak());
                        });
                        if let Some(tex) = self.get_or_load_chat_sticker(st, ctx) {
                            let f = &st.frames[0];
                            let scale = 110.0 / (f.width.max(f.height).max(1) as f32);
                            let disp = Vec2::new(f.width as f32 * scale, f.height as f32 * scale);
                            ui.add(egui::Image::new(&tex).fit_to_exact_size(disp));
                        }
                    }
                }
            }
            if self.scroll_chat_to_bottom {
                ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                self.scroll_chat_to_bottom = false;
            }
        });
    }

    fn render_soundboard_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("🔊 Unlimited Soundboard").strong().size(16.0).color(Color32::WHITE));
            ui.separator();
            if ui.button("+ Add Sounds...").clicked() {
                if let Some(files) = rfd::FileDialog::new()
                    .add_filter("Audio", &["wav", "mp3", "ogg", "flac", "m4a", "aac"])
                    .pick_files()
                {
                    let mut count = 0;
                    for f in files {
                        if self.media.import_sound(&f).is_ok() {
                            count += 1;
                        }
                    }
                    self.sounds = self.media.scan_sounds();
                    self.status_msg = Some(format!("Imported {count} sound(s)"));
                }
            }
            if ui.button("Rescan").clicked() {
                self.sounds = self.media.scan_sounds();
            }
            if ui.button("Stop All").clicked() {
                self.audio_engine.shared.stop_all_sounds();
            }
            ui.label("Search:");
            ui.add(egui::TextEdit::singleline(&mut self.sound_search).desired_width(150.0));
        });

        let mut vol_changed = false;
        ui.horizontal_wrapped(|ui| {
            vol_changed |= ui
                .add(
                    egui::Slider::new(&mut self.config.local_soundboard_volume, 0.0..=1.5)
                        .text("Local Monitor"),
                )
                .changed();
            vol_changed |= ui
                .add(
                    egui::Slider::new(&mut self.config.remote_soundboard_volume, 0.0..=1.5)
                        .text("Peers SB Vol"),
                )
                .changed();
        });
        if vol_changed {
            self.sync_audio_settings();
            self.save_config();
        }

        ui.label(
            RichText::new(format!(
                "{} clips — folder: {}",
                self.sounds.len(),
                self.paths.sounds_dir.display()
            ))
            .weak()
            .small(),
        );
        ui.separator();

        let q = self.sound_search.trim().to_lowercase();
        let filtered: Vec<SoundEntry> = self
            .sounds
            .iter()
            .filter(|s| q.is_empty() || s.name.to_lowercase().contains(&q))
            .cloned()
            .collect();

        if filtered.is_empty() {
            ui.label(RichText::new("No sounds yet. Click '+ Add Sounds...' or drop .mp3/.wav/.ogg/.flac files into the sounds folder.").weak());
            return;
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for s in filtered {
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(43, 45, 49))
                        .corner_radius(8.0)
                        .inner_margin(6.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui
                                    .add_sized([132.0, 38.0], egui::Button::new(format!("🔊 {}", s.name)))
                                    .clicked()
                                {
                                    self.play_sound_entry(&s);
                                }
                                if ui.small_button("×").on_hover_text("Delete sound").clicked() {
                                    if self.media.delete_file(&s.path).is_ok() {
                                        self.sounds = self.media.scan_sounds();
                                    }
                                }
                            });
                        });
                }
            });
        });
    }

    fn render_stickers_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("🖼 Stickers & Corner Overlay").strong().size(16.0).color(Color32::WHITE));
            ui.separator();
            if ui.button("+ Add Stickers...").clicked() {
                if let Some(files) = rfd::FileDialog::new()
                    .add_filter("Images / GIF", &["png", "jpg", "jpeg", "webp", "gif"])
                    .pick_files()
                {
                    let mut count = 0;
                    for f in files {
                        if self.media.import_sticker(&f).is_ok() {
                            count += 1;
                        }
                    }
                    self.stickers = self.media.scan_stickers();
                    self.status_msg = Some(format!("Imported {count} sticker(s)"));
                }
            }
            if ui.button("Rescan").clicked() {
                self.stickers = self.media.scan_stickers();
            }
            ui.label("Search:");
            ui.add(egui::TextEdit::singleline(&mut self.sticker_search).desired_width(140.0));
        });

        ui.group(|ui| {
            let mut ov_changed = false;
            ui.horizontal_wrapped(|ui| {
                ov_changed |= ui
                    .checkbox(&mut self.config.overlay_enabled, "Corner Overlay")
                    .changed();
                ov_changed |= ui
                    .checkbox(
                        &mut self.config.show_own_stickers_in_overlay,
                        "Show Own Stickers",
                    )
                    .changed();
                ui.label("Corner:");
                egui::ComboBox::from_id_salt("ov_corner")
                    .selected_text(self.config.overlay_corner.label())
                    .show_ui(ui, |ui| {
                        for c in OverlayCorner::ALL {
                            if ui
                                .selectable_value(&mut self.config.overlay_corner, c, c.label())
                                .changed()
                            {
                                ov_changed = true;
                            }
                        }
                    });
                ov_changed |= ui
                    .add(egui::Slider::new(&mut self.config.overlay_size, 96..=320).text("Size"))
                    .changed();
                ov_changed |= ui
                    .add(
                        egui::Slider::new(&mut self.config.overlay_duration_ms, 1000..=10_000)
                            .text("Duration ms"),
                    )
                    .changed();
            });
            if ov_changed {
                self.sync_overlay_settings();
                self.save_config();
            }

            let (wl_ok, wl_err) = {
                let inner = self.overlay.inner.lock().unwrap();
                (inner.wayland_active, inner.wayland_error.clone())
            };
            if wl_ok {
                ui.colored_label(
                    Color32::from_rgb(67, 181, 129),
                    "Overlay: Native Wayland Layer-Shell (click-through, no focus steal)",
                );
            } else if let Some(err) = wl_err {
                ui.colored_label(
                    Color32::YELLOW,
                    format!("Wayland Layer-Shell unavailable ({err}); using viewport fallback"),
                );
            } else {
                ui.label(RichText::new("Overlay: Transparent Always-On-Top Viewport").weak().small());
            }
        });

        ui.label(
            RichText::new(format!(
                "{} stickers — folder: {}",
                self.stickers.len(),
                self.paths.stickers_dir.display()
            ))
            .weak()
            .small(),
        );
        ui.separator();

        let q = self.sticker_search.trim().to_lowercase();
        let filtered: Vec<StickerEntry> = self
            .stickers
            .iter()
            .filter(|s| q.is_empty() || s.name.to_lowercase().contains(&q))
            .cloned()
            .collect();

        if filtered.is_empty() {
            ui.label(RichText::new("No stickers yet. Click '+ Add Stickers...' to add PNG/JPG/WebP/GIF memes!").weak());
            return;
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for st in filtered {
                    let thumb = self.get_or_load_thumb(&st, ctx);
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(43, 45, 49))
                        .corner_radius(8.0)
                        .inner_margin(6.0)
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                let clicked = if let Some(tex) = thumb {
                                    ui.add(egui::ImageButton::new(
                                        egui::Image::new(&tex).fit_to_exact_size(Vec2::new(82.0, 82.0)),
                                    ))
                                    .clicked()
                                } else {
                                    ui.add_sized([82.0, 82.0], egui::Button::new(&st.name))
                                        .clicked()
                                };
                                if clicked {
                                    self.send_sticker_entry(&st);
                                }
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(&st.name).small());
                                    if ui.small_button("×").on_hover_text("Delete sticker").clicked() {
                                        if self.media.delete_file(&st.path).is_ok() {
                                            self.sticker_thumbs.remove(&st.path);
                                            self.stickers = self.media.scan_stickers();
                                        }
                                    }
                                });
                            });
                        });
                }
            });
        });
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("⚙ Settings, Groups & In-Game Hotkeys").strong().size(16.0).color(Color32::WHITE));
        ui.separator();

        egui::ScrollArea::vertical().show(ui, |ui| {
            // Identity & Group options
            ui.group(|ui| {
                ui.heading("Profile & Groups");
                ui.horizontal(|ui| {
                    ui.label("Display Name:");
                    if ui
                        .add(egui::TextEdit::singleline(&mut self.config.display_name).desired_width(140.0))
                        .lost_focus()
                    {
                        let _ = self
                            .net
                            .cmd_tx
                            .send(NetCommand::SetDisplayName(self.config.display_name.clone()));
                        self.save_config();
                    }
                    if ui
                        .checkbox(&mut self.config.auto_join_group, "Auto-join selected group on startup")
                        .changed()
                    {
                        self.save_config();
                    }
                });

                let g_idx = self.active_group_idx();
                if let Some(group) = self.config.groups.get_mut(g_idx) {
                    let mut group_changed = false;
                    ui.horizontal(|ui| {
                        ui.label("Selected Group Name:");
                        if ui
                            .add(egui::TextEdit::singleline(&mut group.name).desired_width(160.0))
                            .changed()
                        {
                            group.badge = make_badge(&group.name);
                            group_changed = true;
                        }
                    });
                    if group_changed {
                        self.save_config();
                    }
                    if self.config.groups.len() > 1
                        && ui
                            .add(
                                egui::Button::new("Delete This Group")
                                    .fill(Color32::from_rgb(130, 45, 48)),
                            )
                            .clicked()
                    {
                        self.config.groups.remove(g_idx);
                        self.config.selected_group = 0;
                        self.joined_group_idx = None;
                        self.save_config();
                    }
                }
            });

            ui.add_space(6.0);
            // Voice & Audio Devices
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.heading("Voice & Audio Devices");
                    ui.label(
                        RichText::new(format!("Backend: {}", self.audio_engine.backend_name))
                            .small()
                            .color(Color32::from_rgb(67, 181, 129)),
                    );
                });
                if let Some(err) = &self.audio_engine.input_error {
                    ui.colored_label(Color32::YELLOW, format!("Mic warning: {err}"));
                }
                if let Some(err) = &self.audio_engine.output_error {
                    ui.colored_label(Color32::YELLOW, format!("Speaker warning: {err}"));
                }
                let mut changed = false;
                changed |= ui
                    .add(egui::Slider::new(&mut self.config.master_voice_volume, 0.0..=2.0).text("Master Voice Vol"))
                    .changed();
                changed |= ui
                    .add(egui::Slider::new(&mut self.config.mic_gain, 0.2..=3.0).text("Mic Gain"))
                    .changed();
                changed |= ui
                    .add(egui::Slider::new(&mut self.config.vad_threshold, 0.001..=0.2).text("Voice Gate (VAD)"))
                    .changed();

                ui.horizontal(|ui| {
                    changed |= ui
                        .checkbox(&mut self.config.push_to_talk, "Push-to-Talk (PTT)")
                        .changed();
                    if self.config.push_to_talk {
                        ui.label("Key:");
                        if ui
                            .add(egui::TextEdit::singleline(&mut self.config.ptt_key).desired_width(90.0))
                            .changed()
                        {
                            self.hotkey_ctrl
                                .update_bindings(self.config.hotkeys.clone(), self.config.ptt_key.clone());
                            changed = true;
                        }
                        let hold_btn = ui.button("Hold to Talk");
                        self.audio_engine
                            .shared
                            .ptt_held
                            .store(hold_btn.is_pointer_button_down_on(), Ordering::Relaxed);
                    }
                });
                if changed {
                    self.sync_audio_settings();
                    self.save_config();
                }

                let mut restart_audio = false;
                ui.horizontal_wrapped(|ui| {
                    ui.label("Input:");
                    let cur_in = self
                        .config
                        .input_device
                        .clone()
                        .unwrap_or_else(|| "System Default".into());
                    egui::ComboBox::from_id_salt("in_dev")
                        .selected_text(cur_in)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(self.config.input_device.is_none(), "System Default")
                                .clicked()
                            {
                                self.config.input_device = None;
                                restart_audio = true;
                            }
                            for d in &self.input_devices {
                                let sel = self.config.input_device.as_deref() == Some(d.as_str());
                                if ui.selectable_label(sel, d).clicked() {
                                    self.config.input_device = Some(d.clone());
                                    restart_audio = true;
                                }
                            }
                        });

                    ui.label("Output:");
                    let cur_out = self
                        .config
                        .output_device
                        .clone()
                        .unwrap_or_else(|| "System Default".into());
                    egui::ComboBox::from_id_salt("out_dev")
                        .selected_text(cur_out)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(self.config.output_device.is_none(), "System Default")
                                .clicked()
                            {
                                self.config.output_device = None;
                                restart_audio = true;
                            }
                            for d in &self.output_devices {
                                let sel = self.config.output_device.as_deref() == Some(d.as_str());
                                if ui.selectable_label(sel, d).clicked() {
                                    self.config.output_device = Some(d.clone());
                                    restart_audio = true;
                                }
                            }
                        });

                    if ui.button("Refresh").clicked() {
                        self.input_devices = list_input_devices();
                        self.output_devices = list_output_devices();
                    }
                });
                if restart_audio {
                    self.audio_engine.restart_devices(
                        self.config.input_device.as_deref(),
                        self.config.output_device.as_deref(),
                    );
                    self.save_config();
                }
            });

            ui.add_space(6.0);
            // Hotkeys & Wayland triggers
            let hk_status = self.hotkey_ctrl.status.lock().unwrap().clone();
            ui.group(|ui| {
                ui.heading("In-Game Triggers & Hotkeys");
                if hk_status.global_hotkey_active {
                    ui.colored_label(Color32::from_rgb(67, 181, 129), "Global Hotkeys: Active (Windows / X11)");
                }
                #[cfg(target_os = "linux")]
                {
                    if hk_status.evdev_devices_opened > 0 {
                        ui.colored_label(
                            Color32::from_rgb(67, 181, 129),
                            format!(
                                "Linux evdev In-Game Listener: Active ({} devices)",
                                hk_status.evdev_devices_opened
                            ),
                        );
                    } else if hk_status.evdev_permission_denied {
                        ui.colored_label(
                            Color32::GOLD,
                            "Linux evdev needs 'input' group permission for direct in-game hotkeys:",
                        );
                        ui.code("sudo usermod -aG input $USER   # then log out & back in");
                    }
                }
                ui.label(RichText::new("KDE Plasma Wayland Shortcuts (works in any fullscreen game):").small().strong());
                ui.code("tailvoice quick-bar\ntailvoice send-sticker <name>\ntailvoice play-sound <name>\ntailvoice toggle-mute");

                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.label("Key:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_hk_combo)
                            .hint_text("F8, Alt+1, Mouse4")
                            .desired_width(110.0),
                    );
                    egui::ComboBox::from_id_salt("hk_kind")
                        .selected_text(match self.new_hk_kind {
                            NewHotkeyKind::SendSticker => "Send Sticker",
                            NewHotkeyKind::PlaySound => "Play Sound",
                            NewHotkeyKind::StopSounds => "Stop Sounds",
                            NewHotkeyKind::ToggleMute => "Toggle Mute",
                            NewHotkeyKind::ToggleDeafen => "Toggle Deafen",
                            NewHotkeyKind::ToggleQuickBar => "Toggle Quick Bar",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.new_hk_kind, NewHotkeyKind::SendSticker, "Send Sticker");
                            ui.selectable_value(&mut self.new_hk_kind, NewHotkeyKind::PlaySound, "Play Sound");
                            ui.selectable_value(&mut self.new_hk_kind, NewHotkeyKind::ToggleQuickBar, "Toggle Quick Bar");
                            ui.selectable_value(&mut self.new_hk_kind, NewHotkeyKind::ToggleMute, "Toggle Mute");
                            ui.selectable_value(&mut self.new_hk_kind, NewHotkeyKind::ToggleDeafen, "Toggle Deafen");
                            ui.selectable_value(&mut self.new_hk_kind, NewHotkeyKind::StopSounds, "Stop Sounds");
                        });
                    if matches!(
                        self.new_hk_kind,
                        NewHotkeyKind::SendSticker | NewHotkeyKind::PlaySound
                    ) {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_hk_arg)
                                .hint_text("name")
                                .desired_width(120.0),
                        );
                    }
                    if ui.button("Add").clicked() && !self.new_hk_combo.trim().is_empty() {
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
                        self.config.hotkeys.push(HotkeyBinding {
                            combo: self.new_hk_combo.trim().to_string(),
                            action,
                        });
                        self.hotkey_ctrl
                            .update_bindings(self.config.hotkeys.clone(), self.config.ptt_key.clone());
                        self.save_config();
                    }
                });

                let mut del_idx: Option<usize> = None;
                for (idx, b) in self.config.hotkeys.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&b.combo).monospace().strong());
                        ui.label("→");
                        ui.label(b.action.describe());
                        if ui.small_button("×").clicked() {
                            del_idx = Some(idx);
                        }
                    });
                }
                if let Some(i) = del_idx {
                    self.config.hotkeys.remove(i);
                    self.hotkey_ctrl
                        .update_bindings(self.config.hotkeys.clone(), self.config.ptt_key.clone());
                    self.save_config();
                }
            });
        });
    }

    fn render_quick_bar(&mut self, ctx: &egui::Context) {
        if !self.quick_bar_open {
            return;
        }
        let vp_id = ViewportId::from_hash_of("tailvoice_quick_bar");
        let builder = ViewportBuilder::default()
            .with_title("TailVoice Quick Send")
            .with_decorations(false)
            .with_always_on_top()
            .with_inner_size([460.0, 290.0]);

        let mut close_now = false;
        let mut clicked_sticker: Option<StickerEntry> = None;
        let mut clicked_sound: Option<SoundEntry> = None;

        let stickers = self.stickers.clone();
        let sounds = self.sounds.clone();

        ctx.show_viewport_immediate(vp_id, builder, |qb_ctx, _| {
            if qb_ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                close_now = true;
            }
            egui::CentralPanel::default().show(qb_ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("⚡ Quick Sticker & Soundboard").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Esc / Close").clicked() {
                            close_now = true;
                        }
                    });
                });
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.quick_bar_query)
                        .hint_text("Type to filter stickers & sounds...")
                        .desired_width(ui.available_width()),
                );
                resp.request_focus();

                let q = self.quick_bar_query.trim().to_lowercase();
                ui.separator();

                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.label(RichText::new("Stickers").small().weak());
                    ui.horizontal_wrapped(|ui| {
                        for st in stickers
                            .iter()
                            .filter(|s| q.is_empty() || s.name.to_lowercase().contains(&q))
                            .take(24)
                        {
                            if ui.button(format!("🖼 {}", st.name)).clicked() {
                                clicked_sticker = Some(st.clone());
                                close_now = true;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(RichText::new("Sounds").small().weak());
                    ui.horizontal_wrapped(|ui| {
                        for s in sounds
                            .iter()
                            .filter(|s| q.is_empty() || s.name.to_lowercase().contains(&q))
                            .take(24)
                        {
                            if ui.button(format!("🔊 {}", s.name)).clicked() {
                                clicked_sound = Some(s.clone());
                                close_now = true;
                            }
                        }
                    });
                });
            });
        });

        if let Some(st) = clicked_sticker {
            self.send_sticker_entry(&st);
        }
        if let Some(s) = clicked_sound {
            self.play_sound_entry(&s);
        }
        if close_now {
            self.quick_bar_open = false;
        }
    }

    fn get_or_load_thumb(&mut self, entry: &StickerEntry, ctx: &egui::Context) -> Option<TextureHandle> {
        if let Some(tex) = self.sticker_thumbs.get(&entry.path) {
            return Some(tex.clone());
        }
        if let Ok(decoded) = self.media.load_sticker(entry) {
            if let Some(frame) = decoded.frames.first() {
                let img = ColorImage::from_rgba_unmultiplied(
                    [frame.width as usize, frame.height as usize],
                    &frame.rgba,
                );
                let tex = ctx.load_texture(
                    format!("thumb_{}", entry.name),
                    img,
                    TextureOptions::LINEAR,
                );
                self.sticker_thumbs.insert(entry.path.clone(), tex.clone());
                return Some(tex);
            }
        }
        None
    }

    fn get_or_load_chat_sticker(
        &mut self,
        st: &DecodedSticker,
        ctx: &egui::Context,
    ) -> Option<TextureHandle> {
        if let Some(tex) = self.chat_sticker_textures.get(&st.hash) {
            return Some(tex.clone());
        }
        let frame = st.frames.first()?;
        let img = ColorImage::from_rgba_unmultiplied(
            [frame.width as usize, frame.height as usize],
            &frame.rgba,
        );
        let tex = ctx.load_texture(format!("chat_{}", st.label), img, TextureOptions::LINEAR);
        self.chat_sticker_textures.insert(st.hash, tex.clone());
        Some(tex)
    }
}

impl eframe::App for TailVoiceApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_events();

        // Cross-platform corner overlay (Windows & X11 fallback; Wayland uses native Layer-Shell thread)
        render_viewport_overlay(ctx, &self.overlay, &mut self.overlay_tex_cache);
        self.render_quick_bar(ctx);

        // Far-left Discord-style Groups Rail
        egui::SidePanel::left("group_rail")
            .resizable(false)
            .exact_width(64.0)
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(30, 31, 34)))
            .show(ctx, |ui| {
                self.render_group_rail(ui);
            });

        // Second Sidebar: Channels, Squad Members & User Dock
        egui::SidePanel::left("squad_sidebar")
            .resizable(true)
            .default_width(230.0)
            .min_width(205.0)
            .max_width(300.0)
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(43, 45, 49)))
            .show(ctx, |ui| {
                self.render_channel_sidebar(ui, ctx);
            });

        if let Some(msg) = &self.status_msg {
            egui::TopBottomPanel::bottom("status_strip")
                .frame(
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(35, 36, 40))
                        .inner_margin(egui::Margin::symmetric(10, 3)),
                )
                .show(ctx, |ui| {
                    ui.label(RichText::new(msg).small().weak());
                });
        }

        // Main Content Pane
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(49, 51, 56))
                    .inner_margin(10.0),
            )
            .show(ctx, |ui| match self.view {
                View::Chat => self.render_chat_view(ui, ctx),
                View::Soundboard => self.render_soundboard_tab(ui),
                View::Stickers => self.render_stickers_tab(ui, ctx),
                View::Settings => self.render_settings_tab(ui),
            });

        ctx.request_repaint_after(Duration::from_millis(50));
    }
}

fn channel_item(ui: &mut egui::Ui, label: &str, selected: bool, highlight: bool) -> bool {
    let fill = if selected {
        Color32::from_rgb(64, 66, 73)
    } else {
        Color32::TRANSPARENT
    };
    let color = if selected || highlight {
        Color32::WHITE
    } else {
        Color32::from_rgb(148, 155, 164)
    };
    let btn = egui::Button::new(RichText::new(label).color(color).size(13.5))
        .fill(fill)
        .corner_radius(CornerRadius::same(5))
        .min_size(Vec2::new(ui.available_width() - 8.0, 28.0));
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.add(btn).clicked()
    })
    .inner
}

fn sender_color(name: &str, is_self: bool) -> Color32 {
    if is_self {
        return Color32::from_rgb(125, 210, 255);
    }
    let palette = [
        Color32::from_rgb(244, 154, 193),
        Color32::from_rgb(166, 227, 161),
        Color32::from_rgb(249, 226, 175),
        Color32::from_rgb(203, 166, 247),
        Color32::from_rgb(148, 226, 213),
        Color32::from_rgb(250, 179, 135),
    ];
    let hash: usize = name.bytes().fold(0usize, |acc, b| acc.wrapping_add(b as usize));
    palette[hash % palette.len()]
}

fn format_age(at: Instant) -> String {
    let secs = at.elapsed().as_secs();
    if secs < 10 {
        "now".into()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

fn configure_discord_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_corner_radius = 8.0.into();
    visuals.panel_fill = Color32::from_rgb(49, 51, 56);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(56, 58, 64);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(70, 73, 80);
    visuals.widgets.active.bg_fill = Color32::from_rgb(88, 101, 242);
    ctx.set_visuals(visuals);
}
