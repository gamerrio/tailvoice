#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
#[cfg(target_os = "linux")]
mod audio_pipewire;
mod chat_store;
mod codec;
mod config;
mod ipc;
mod media;
mod music;
mod net;
mod overlay;
mod screen;
mod protocol;

use crate::config::AppPaths;
use crate::ipc::send_ipc_command;

/// WebKitGTK's explicit-sync path can make the pointer stutter on NVIDIA
/// Wayland setups. Falling back to implicit sync keeps hardware acceleration,
/// and users can still opt out by exporting the variable themselves.
#[cfg(target_os = "linux")]
fn tune_linux_graphics() {
    let nvidia = std::path::Path::new("/proc/driver/nvidia/version").exists()
        || std::path::Path::new("/sys/module/nvidia").exists();
    if nvidia && std::env::var_os("__NV_DISABLE_EXPLICIT_SYNC").is_none() {
        std::env::set_var("__NV_DISABLE_EXPLICIT_SYNC", "1");
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    tune_linux_graphics();

    let paths = AppPaths::resolve();
    let config = paths.load_config();

    // CLI trigger mode: e.g. `tailvoice send-sticker gg`,
    // `tailvoice play-sound airhorn`, `tailvoice quick-bar`.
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

    app::run();
}
