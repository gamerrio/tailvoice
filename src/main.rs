#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
#[cfg(target_os = "linux")]
mod audio_pipewire;
mod codec;
mod config;
mod ipc;
mod media;
mod net;
mod overlay;
mod protocol;
mod ui;

use crate::audio::{AudioEngine, AudioSettings, OutboundAudio};
use crate::config::AppPaths;
use crate::ipc::{send_ipc_command, start_ipc_server, AppCommand, HotkeyController};
use crate::media::MediaLibrary;
use crate::net::{start_network, ReceivedChatEvent, ReceivedStickerEvent};
use crate::overlay::{start_overlay_backend, OverlaySettings, OverlayShared};
use crate::ui::TailVoiceApp;
use std::sync::Arc;

fn main() {
    let paths = AppPaths::resolve();
    let config = paths.load_config();

    // CLI trigger mode: e.g. `tailvoice send-sticker gg`, `tailvoice play-sound airhorn`, `tailvoice quick-bar`
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        let cmd_line = args.join(" ");
        match send_ipc_command(config.ipc_port, &cmd_line) {
            Ok(resp) => {
                println!("{resp}");
                return;
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    }

    let media = Arc::new(MediaLibrary::new(
        paths.sounds_dir.clone(),
        paths.stickers_dir.clone(),
        paths.cache_dir.clone(),
    ));

    let overlay = OverlayShared::new(OverlaySettings {
        enabled: config.overlay_enabled,
        corner: config.overlay_corner,
        size: config.overlay_size,
        margin: config.overlay_margin,
        duration_ms: config.overlay_duration_ms,
    });
    start_overlay_backend(Arc::clone(&overlay));

    let (audio_out_tx, audio_out_rx) = crossbeam_channel::bounded::<OutboundAudio>(64);
    let audio_engine = AudioEngine::start(
        AudioSettings {
            vad_threshold: config.vad_threshold,
            push_to_talk: config.push_to_talk,
            mic_gain: config.mic_gain,
            master_voice_volume: config.master_voice_volume,
            local_soundboard_volume: config.local_soundboard_volume,
            remote_soundboard_volume: config.remote_soundboard_volume,
        },
        config.input_device.as_deref(),
        config.output_device.as_deref(),
        audio_out_tx,
    );

    let (sticker_rx_tx, sticker_rx_rx) = crossbeam_channel::unbounded::<ReceivedStickerEvent>();
    let (chat_rx_tx, chat_rx_rx) = crossbeam_channel::unbounded::<ReceivedChatEvent>();

    let initial_peers: Vec<String> = if config.auto_join_group {
        config
            .groups
            .get(config.selected_group)
            .map(|g| g.members.iter().map(|m| m.addr.clone()).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let net = start_network(
        config.listen_port,
        config.display_name.clone(),
        initial_peers,
        Arc::clone(&audio_engine.shared),
        Arc::clone(&media),
        audio_out_rx,
        sticker_rx_tx,
        chat_rx_tx,
    );

    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AppCommand>();
    if let Some(err) = start_ipc_server(config.ipc_port, cmd_tx.clone()) {
        eprintln!("{err}");
    }
    let hotkey_ctrl = HotkeyController::start(
        config.hotkeys.clone(),
        config.ptt_key.clone(),
        cmd_tx,
        Arc::clone(&audio_engine.shared),
    );

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([720.0, 480.0])
            .with_title("TailVoice — Squad Voice, Chat, Soundboard & Stickers"),
        ..Default::default()
    };

    if let Err(err) = eframe::run_native(
        "TailVoice",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(TailVoiceApp::new(
                cc,
                paths,
                config,
                audio_engine,
                net,
                media,
                overlay,
                hotkey_ctrl,
                cmd_rx,
                sticker_rx_rx,
                chat_rx_rx,
            )))
        }),
    ) {
        eprintln!("Failed to launch UI: {err}");
        std::process::exit(1);
    }
}
