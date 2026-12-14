use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_PORT: u16 = 47777;
pub const DEFAULT_IPC_PORT: u16 = 47778;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeChoice {
    Discord,
    Midnight,
    CatppuccinMocha,
    TokyoNight,
    Nord,
    Dracula,
    GruvboxDark,
    Oxocarbon,
    Light,
}

impl std::fmt::Display for ThemeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl ThemeChoice {
    pub const ALL: [ThemeChoice; 9] = [
        ThemeChoice::Discord,
        ThemeChoice::Midnight,
        ThemeChoice::CatppuccinMocha,
        ThemeChoice::TokyoNight,
        ThemeChoice::Nord,
        ThemeChoice::Dracula,
        ThemeChoice::GruvboxDark,
        ThemeChoice::Oxocarbon,
        ThemeChoice::Light,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ThemeChoice::Discord => "Discord",
            ThemeChoice::Midnight => "Midnight",
            ThemeChoice::CatppuccinMocha => "Catppuccin",
            ThemeChoice::TokyoNight => "Tokyo Night",
            ThemeChoice::Nord => "Nord",
            ThemeChoice::Dracula => "Dracula",
            ThemeChoice::GruvboxDark => "Gruvbox",
            ThemeChoice::Oxocarbon => "Oxocarbon",
            ThemeChoice::Light => "Light",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverlayCorner {
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

impl std::fmt::Display for OverlayCorner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl OverlayCorner {
    pub const ALL: [OverlayCorner; 4] = [
        OverlayCorner::TopRight,
        OverlayCorner::TopLeft,
        OverlayCorner::BottomRight,
        OverlayCorner::BottomLeft,
    ];

    pub fn label(self) -> &'static str {
        match self {
            OverlayCorner::TopRight => "Top Right",
            OverlayCorner::TopLeft => "Top Left",
            OverlayCorner::BottomRight => "Bottom Right",
            OverlayCorner::BottomLeft => "Bottom Left",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPeer {
    pub name: String,
    pub addr: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGroup {
    pub name: String,
    pub badge: String,
    pub members: Vec<SavedPeer>,
}

impl PeerGroup {
    pub fn new(name: impl Into<String>, members: Vec<SavedPeer>) -> Self {
        let name = name.into();
        let badge = make_badge(&name);
        Self {
            name,
            badge,
            members,
        }
    }
}

pub fn make_badge(name: &str) -> String {
    let initials: String = name
        .split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    if initials.is_empty() {
        "SQ".into()
    } else {
        initials
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HotkeyAction {
    SendSticker(String),
    PlaySound(String),
    StopSounds,
    ToggleMute,
    ToggleDeafen,
    ToggleQuickBar,
}

impl HotkeyAction {
    pub fn describe(&self) -> String {
        match self {
            HotkeyAction::SendSticker(s) => format!("Sticker: {s}"),
            HotkeyAction::PlaySound(s) => format!("Sound: {s}"),
            HotkeyAction::StopSounds => "Stop All Sounds".into(),
            HotkeyAction::ToggleMute => "Toggle Mute".into(),
            HotkeyAction::ToggleDeafen => "Toggle Deafen".into(),
            HotkeyAction::ToggleQuickBar => "Toggle Quick Bar".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyBinding {
    /// Human-readable combo like "Alt+1", "F8", "Ctrl+Shift+S"
    pub combo: String,
    pub action: HotkeyAction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub display_name: String,
    pub listen_port: u16,
    pub ipc_port: u16,
    pub saved_peers: Vec<SavedPeer>,
    pub groups: Vec<PeerGroup>,
    pub selected_group: usize,
    pub auto_join_group: bool,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub vad_threshold: f32,
    pub push_to_talk: bool,
    pub ptt_key: String,
    pub mic_gain: f32,
    pub master_voice_volume: f32,
    pub local_soundboard_volume: f32,
    pub remote_soundboard_volume: f32,
    pub overlay_enabled: bool,
    pub overlay_corner: OverlayCorner,
    pub overlay_size: u32,
    pub overlay_duration_ms: u64,
    pub overlay_margin: i32,
    pub show_own_stickers_in_overlay: bool,
    pub hotkeys: Vec<HotkeyBinding>,
    pub theme: ThemeChoice,
    pub auto_sync_stickers: bool,
    pub auto_sync_sounds: bool,
    /// Closing the window hides it to the tray and keeps voice/music alive.
    pub close_to_tray: bool,
    /// Local (never broadcast) volume of shared group music, 0.0-2.0.
    pub music_volume: f32,
    /// Screen-share capture cap: scaled-to width in pixels.
    pub screen_max_width: u32,
    pub screen_fps: u32,
    pub screen_bitrate_kbps: u32,
    /// Local volume for peers' shared screen/game audio.
    pub screen_audio_volume: f32,
    /// Last picked capture source ("monitor:<i>"/"window:<id>"), reused
    /// on the next share; falls back to the primary display if gone.
    pub screen_source: Option<String>,
    /// Human label of the last picked source, for display/notify.
    pub screen_source_label: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "Player".to_string());
        Self {
            display_name: user,
            listen_port: DEFAULT_PORT,
            ipc_port: DEFAULT_IPC_PORT,
            saved_peers: Vec::new(),
            groups: vec![PeerGroup::new("Main Squad", Vec::new())],
            selected_group: 0,
            auto_join_group: true,
            input_device: None,
            output_device: None,
            vad_threshold: 0.02,
            push_to_talk: false,
            ptt_key: "AltRight".to_string(),
            mic_gain: 1.0,
            master_voice_volume: 1.0,
            local_soundboard_volume: 0.65,
            remote_soundboard_volume: 0.85,
            overlay_enabled: true,
            overlay_corner: OverlayCorner::TopRight,
            overlay_size: 168,
            overlay_duration_ms: 3200,
            overlay_margin: 24,
            show_own_stickers_in_overlay: true,
            hotkeys: vec![
                HotkeyBinding {
                    combo: "F8".into(),
                    action: HotkeyAction::ToggleQuickBar,
                },
                HotkeyBinding {
                    combo: "F9".into(),
                    action: HotkeyAction::ToggleMute,
                },
                HotkeyBinding {
                    combo: "F10".into(),
                    action: HotkeyAction::StopSounds,
                },
            ],
            theme: ThemeChoice::Discord,
            auto_sync_stickers: true,
            auto_sync_sounds: true,
            close_to_tray: true,
            music_volume: 0.8,
            screen_max_width: 1280,
            screen_fps: 30,
            screen_bitrate_kbps: 2500,
            screen_audio_volume: 1.0,
            screen_source: None,
            screen_source_label: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub config_file: PathBuf,
    pub sounds_dir: PathBuf,
    pub stickers_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub media_dir: PathBuf,
    pub chat_dir: PathBuf,
    pub music_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Self {
        if let Some(proj) = ProjectDirs::from("", "", "tailvoice") {
            let cfg_dir = proj.config_dir().to_path_buf();
            let data_dir = proj.data_local_dir().to_path_buf();
            let paths = Self {
                config_file: cfg_dir.join("config.json"),
                sounds_dir: data_dir.join("sounds"),
                stickers_dir: data_dir.join("stickers"),
                cache_dir: data_dir.join("cache"),
                media_dir: data_dir.join("media"),
                chat_dir: data_dir.join("chat"),
                music_dir: data_dir.join("music"),
            };
            let _ = fs::create_dir_all(&cfg_dir);
            let _ = fs::create_dir_all(&paths.sounds_dir);
            let _ = fs::create_dir_all(&paths.stickers_dir);
            let _ = fs::create_dir_all(&paths.cache_dir);
            let _ = fs::create_dir_all(&paths.media_dir);
            let _ = fs::create_dir_all(&paths.chat_dir);
            let _ = fs::create_dir_all(&paths.music_dir);
            paths
        } else {
            let base = PathBuf::from(".tailvoice");
            let paths = Self {
                config_file: base.join("config.json"),
                sounds_dir: base.join("sounds"),
                stickers_dir: base.join("stickers"),
                cache_dir: base.join("cache"),
                media_dir: base.join("media"),
                chat_dir: base.join("chat"),
                music_dir: base.join("music"),
            };
            let _ = fs::create_dir_all(&paths.sounds_dir);
            let _ = fs::create_dir_all(&paths.stickers_dir);
            let _ = fs::create_dir_all(&paths.cache_dir);
            let _ = fs::create_dir_all(&paths.media_dir);
            let _ = fs::create_dir_all(&paths.chat_dir);
            let _ = fs::create_dir_all(&paths.music_dir);
            paths
        }
    }

    pub fn load_config(&self) -> AppConfig {
        match fs::read_to_string(&self.config_file) {
            Ok(txt) => {
                let mut cfg: AppConfig = serde_json::from_str(&txt).unwrap_or_default();
                if cfg.groups.is_empty() {
                    let legacy = std::mem::take(&mut cfg.saved_peers);
                    cfg.groups.push(PeerGroup::new("Main Squad", legacy));
                } else if !cfg.saved_peers.is_empty()
                    && cfg.groups.len() == 1
                    && cfg.groups[0].members.is_empty()
                {
                    cfg.groups[0].members = std::mem::take(&mut cfg.saved_peers);
                }
                if cfg.selected_group >= cfg.groups.len() {
                    cfg.selected_group = 0;
                }
                let normalize_device = |slot: &mut Option<String>| {
                    if let Some(value) = slot.as_deref() {
                        if value.trim().is_empty()
                            || value.eq_ignore_ascii_case("default")
                            || value.eq_ignore_ascii_case("system default")
                        {
                            *slot = None;
                        }
                    }
                };
                normalize_device(&mut cfg.input_device);
                normalize_device(&mut cfg.output_device);
                cfg
            }
            Err(_) => {
                let cfg = AppConfig::default();
                let _ = self.save_config(&cfg);
                cfg
            }
        }
    }

    pub fn save_config(&self, cfg: &AppConfig) -> std::io::Result<()> {
        if let Some(parent) = self.config_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(cfg).map_err(std::io::Error::other)?;
        fs::write(&self.config_file, json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_saved_peers_migrate_into_group() {
        let dir = std::env::temp_dir().join(format!("tailvoice_cfg_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let cfg_file = dir.join("config.json");
        let legacy_json = r#"{
            "display_name": "Rio",
            "saved_peers": [{"name": "Alex", "addr": "100.64.0.5:47777"}]
        }"#;
        fs::write(&cfg_file, legacy_json).unwrap();

        let paths = AppPaths {
            config_file: cfg_file,
            sounds_dir: dir.clone(),
            stickers_dir: dir.clone(),
            cache_dir: dir.clone(),
            media_dir: dir.clone(),
            chat_dir: dir.clone(),
            music_dir: dir.clone(),
        };
        let loaded = paths.load_config();
        assert_eq!(loaded.groups.len(), 1);
        assert_eq!(loaded.groups[0].members.len(), 1);
        assert_eq!(loaded.groups[0].members[0].addr, "100.64.0.5:47777");
        assert_eq!(loaded.groups[0].badge, "MS");
        let _ = fs::remove_dir_all(&dir);
    }
}
