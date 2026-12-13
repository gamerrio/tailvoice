use crate::audio::AudioShared;
use crate::config::{HotkeyAction, HotkeyBinding};
use crossbeam_channel::Sender;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug)]
pub enum AppCommand {
    SendSticker(String),
    PlaySound(String),
    StopSounds,
    ToggleMute,
    ToggleDeafen,
    ToggleQuickBar,
}

#[derive(Clone, Debug, Default)]
pub struct HotkeyRuntimeStatus {
    pub global_hotkey_active: bool,
    pub evdev_devices_opened: usize,
    pub evdev_permission_denied: bool,
}

pub fn send_ipc_command(ipc_port: u16, command_line: &str) -> Result<String, String> {
    let addr = format!("127.0.0.1:{ipc_port}");
    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("Could not connect to running tailvoice instance on {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    writeln!(stream, "{command_line}").map_err(|e| format!("IPC write failed: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader
        .read_line(&mut resp)
        .map_err(|e| format!("IPC read failed: {e}"))?;
    Ok(resp.trim().to_string())
}

pub fn parse_command_line(line: &str) -> Option<AppCommand> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next()?.to_ascii_lowercase();
    let arg = parts.next().unwrap_or("").trim().to_string();
    match cmd.as_str() {
        "send-sticker" | "sticker" if !arg.is_empty() => Some(AppCommand::SendSticker(arg)),
        "play-sound" | "sound" if !arg.is_empty() => Some(AppCommand::PlaySound(arg)),
        "stop-sounds" | "stop" => Some(AppCommand::StopSounds),
        "toggle-mute" | "mute" => Some(AppCommand::ToggleMute),
        "toggle-deafen" | "deafen" => Some(AppCommand::ToggleDeafen),
        "toggle-quickbar" | "quick-bar" | "quickbar" => Some(AppCommand::ToggleQuickBar),
        _ => None,
    }
}

pub fn start_ipc_server(ipc_port: u16, cmd_tx: Sender<AppCommand>) -> Option<String> {
    let addr = format!("127.0.0.1:{ipc_port}");
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => return Some(format!("IPC bind {addr} failed: {e}")),
    };
    thread::Builder::new()
        .name("ipc-server".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    let mut writer = stream;
                    if let Some(cmd) = parse_command_line(&line) {
                        let _ = cmd_tx.send(cmd);
                        let _ = writeln!(writer, "OK");
                    } else {
                        let _ = writeln!(writer, "ERR unknown command");
                    }
                }
            }
        })
        .expect("spawn ipc-server");
    None
}

pub struct HotkeyController {
    pub status: Arc<Mutex<HotkeyRuntimeStatus>>,
    bindings: Arc<Mutex<Vec<HotkeyBinding>>>,
    ptt_key: Arc<Mutex<String>>,
    manager: Option<GlobalHotKeyManager>,
    id_map: Arc<Mutex<HashMap<u32, HotkeyAction>>>,
}

impl HotkeyController {
    pub fn start(
        bindings: Vec<HotkeyBinding>,
        ptt_key: String,
        cmd_tx: Sender<AppCommand>,
        audio: Arc<AudioShared>,
    ) -> Self {
        let status = Arc::new(Mutex::new(HotkeyRuntimeStatus::default()));
        let bindings_arc = Arc::new(Mutex::new(bindings.clone()));
        let ptt_arc = Arc::new(Mutex::new(ptt_key));
        let id_map = Arc::new(Mutex::new(HashMap::new()));

        let manager = match GlobalHotKeyManager::new() {
            Ok(mgr) => {
                status.lock().unwrap().global_hotkey_active = true;
                Some(mgr)
            }
            Err(_) => None,
        };

        let mut ctrl = Self {
            status: Arc::clone(&status),
            bindings: Arc::clone(&bindings_arc),
            ptt_key: Arc::clone(&ptt_arc),
            manager,
            id_map: Arc::clone(&id_map),
        };
        ctrl.apply_global_hotkeys(&bindings);

        // Listen for global-hotkey events (Windows + X11)
        if ctrl.manager.is_some() {
            let map_clone = Arc::clone(&id_map);
            let tx = cmd_tx.clone();
            thread::Builder::new()
                .name("global-hotkey-rx".into())
                .spawn(move || {
                    let rx = GlobalHotKeyEvent::receiver();
                    while let Ok(ev) = rx.recv() {
                        if ev.state == HotKeyState::Pressed {
                            if let Some(action) = map_clone.lock().unwrap().get(&ev.id).cloned() {
                                let _ = tx.send(action_to_cmd(&action));
                            }
                        }
                    }
                })
                .expect("spawn global-hotkey-rx");
        }

        // Start optional Linux evdev listener (Wayland + Proton fullscreen games when in `input` group)
        #[cfg(target_os = "linux")]
        linux_evdev::spawn_evdev_listeners(
            Arc::clone(&status),
            Arc::clone(&bindings_arc),
            Arc::clone(&ptt_arc),
            cmd_tx,
            audio,
        );
        #[cfg(not(target_os = "linux"))]
        let _ = audio;

        ctrl
    }

    pub fn update_bindings(&mut self, bindings: Vec<HotkeyBinding>, ptt_key: String) {
        *self.bindings.lock().unwrap() = bindings.clone();
        *self.ptt_key.lock().unwrap() = ptt_key;
        self.apply_global_hotkeys(&bindings);
    }

    fn apply_global_hotkeys(&mut self, bindings: &[HotkeyBinding]) {
        let Some(mgr) = &self.manager else {
            return;
        };
        let mut map = self.id_map.lock().unwrap();
        map.clear();
        for b in bindings {
            if let Some(hk) = parse_global_hotkey(&b.combo) {
                let _ = mgr.unregister(hk);
                if mgr.register(hk).is_ok() {
                    map.insert(hk.id(), b.action.clone());
                }
            }
        }
    }
}

fn action_to_cmd(action: &HotkeyAction) -> AppCommand {
    match action {
        HotkeyAction::SendSticker(s) => AppCommand::SendSticker(s.clone()),
        HotkeyAction::PlaySound(s) => AppCommand::PlaySound(s.clone()),
        HotkeyAction::StopSounds => AppCommand::StopSounds,
        HotkeyAction::ToggleMute => AppCommand::ToggleMute,
        HotkeyAction::ToggleDeafen => AppCommand::ToggleDeafen,
        HotkeyAction::ToggleQuickBar => AppCommand::ToggleQuickBar,
    }
}

fn parse_global_hotkey(combo: &str) -> Option<HotKey> {
    let mut mods = Modifiers::empty();
    let mut code: Option<Code> = None;
    for raw in combo.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        match tok.as_str() {
            "ctrl" | "control" => mods |= Modifiers::CONTROL,
            "alt" => mods |= Modifiers::ALT,
            "shift" => mods |= Modifiers::SHIFT,
            "super" | "meta" | "win" => mods |= Modifiers::META,
            _ => {
                code = parse_key_code(&tok);
            }
        }
    }
    let c = code?;
    let mods_opt = if mods.is_empty() { None } else { Some(mods) };
    Some(HotKey::new(mods_opt, c))
}

fn parse_key_code(tok: &str) -> Option<Code> {
    Some(match tok {
        "a" => Code::KeyA,
        "b" => Code::KeyB,
        "c" => Code::KeyC,
        "d" => Code::KeyD,
        "e" => Code::KeyE,
        "f" => Code::KeyF,
        "g" => Code::KeyG,
        "h" => Code::KeyH,
        "i" => Code::KeyI,
        "j" => Code::KeyJ,
        "k" => Code::KeyK,
        "l" => Code::KeyL,
        "m" => Code::KeyM,
        "n" => Code::KeyN,
        "o" => Code::KeyO,
        "p" => Code::KeyP,
        "q" => Code::KeyQ,
        "r" => Code::KeyR,
        "s" => Code::KeyS,
        "t" => Code::KeyT,
        "u" => Code::KeyU,
        "v" => Code::KeyV,
        "w" => Code::KeyW,
        "x" => Code::KeyX,
        "y" => Code::KeyY,
        "z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        "f1" => Code::F1,
        "f2" => Code::F2,
        "f3" => Code::F3,
        "f4" => Code::F4,
        "f5" => Code::F5,
        "f6" => Code::F6,
        "f7" => Code::F7,
        "f8" => Code::F8,
        "f9" => Code::F9,
        "f10" => Code::F10,
        "f11" => Code::F11,
        "f12" => Code::F12,
        "grave" | "`" => Code::Backquote,
        "space" => Code::Space,
        "capslock" => Code::CapsLock,
        "insert" => Code::Insert,
        "home" => Code::Home,
        "end" => Code::End,
        "pageup" => Code::PageUp,
        "pagedown" => Code::PageDown,
        _ => return None,
    })
}

#[cfg(target_os = "linux")]
mod linux_evdev {
    use super::*;
    use evdev::{InputEventKind, Key};
    use std::fs;
    use std::io::ErrorKind;

    pub fn spawn_evdev_listeners(
        status: Arc<Mutex<HotkeyRuntimeStatus>>,
        bindings: Arc<Mutex<Vec<HotkeyBinding>>>,
        ptt_key: Arc<Mutex<String>>,
        cmd_tx: Sender<AppCommand>,
        audio: Arc<AudioShared>,
    ) {
        let mut opened = 0usize;
        let mut perm_denied = false;

        if let Ok(entries) = fs::read_dir("/dev/input") {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !name.starts_with("event") {
                    continue;
                }
                match evdev::Device::open(&path) {
                    Ok(mut dev) => {
                        let has_keys = dev
                            .supported_keys()
                            .map(|k| {
                                k.contains(Key::KEY_ENTER)
                                    || k.contains(Key::KEY_F8)
                                    || k.contains(Key::BTN_EXTRA)
                            })
                            .unwrap_or(false);
                        if !has_keys {
                            continue;
                        }
                        opened += 1;
                        let bindings_c = Arc::clone(&bindings);
                        let ptt_c = Arc::clone(&ptt_key);
                        let tx_c = cmd_tx.clone();
                        let audio_c = Arc::clone(&audio);

                        thread::Builder::new()
                            .name(format!("evdev-{name}"))
                            .spawn(move || {
                                let mut ctrl_held = false;
                                let mut alt_held = false;
                                let mut shift_held = false;

                                while let Ok(events) = dev.fetch_events() {
                                    for ev in events {
                                        let InputEventKind::Key(key) = ev.kind() else {
                                            continue;
                                        };
                                        let val = ev.value(); // 1=press, 0=release, 2=repeat
                                        let pressed = val == 1;
                                        let released = val == 0;

                                        match key {
                                            Key::KEY_LEFTCTRL | Key::KEY_RIGHTCTRL => {
                                                if pressed {
                                                    ctrl_held = true;
                                                } else if released {
                                                    ctrl_held = false;
                                                }
                                            }
                                            Key::KEY_LEFTALT | Key::KEY_RIGHTALT => {
                                                if pressed {
                                                    alt_held = true;
                                                } else if released {
                                                    alt_held = false;
                                                }
                                            }
                                            Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT => {
                                                if pressed {
                                                    shift_held = true;
                                                } else if released {
                                                    shift_held = false;
                                                }
                                            }
                                            _ => {}
                                        }

                                        // Check Push-to-Talk key
                                        if pressed || released {
                                            let target = ptt_c.lock().unwrap().clone();
                                            if parse_evdev_key(&target) == Some(key) {
                                                audio_c.ptt_held.store(pressed, Ordering::Relaxed);
                                            }
                                        }

                                        // Check action hotkeys on press
                                        if pressed {
                                            let list = bindings_c.lock().unwrap().clone();
                                            for b in list {
                                                if matches_evdev_combo(
                                                    &b.combo, key, ctrl_held, alt_held, shift_held,
                                                ) {
                                                    let _ = tx_c.send(action_to_cmd(&b.action));
                                                }
                                            }
                                        }
                                    }
                                }
                            })
                            .ok();
                    }
                    Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                        perm_denied = true;
                    }
                    Err(_) => {}
                }
            }
        }

        let mut st = status.lock().unwrap();
        st.evdev_devices_opened = opened;
        st.evdev_permission_denied = perm_denied && opened == 0;
    }

    fn matches_evdev_combo(
        combo: &str,
        key: Key,
        ctrl_held: bool,
        alt_held: bool,
        shift_held: bool,
    ) -> bool {
        let mut need_ctrl = false;
        let mut need_alt = false;
        let mut need_shift = false;
        let mut main_key: Option<Key> = None;

        for raw in combo.split('+') {
            let tok = raw.trim().to_ascii_lowercase();
            match tok.as_str() {
                "ctrl" | "control" => need_ctrl = true,
                "alt" => need_alt = true,
                "shift" => need_shift = true,
                _ => main_key = parse_evdev_key(&tok),
            }
        }

        main_key == Some(key)
            && (!need_ctrl || ctrl_held)
            && (!need_alt || alt_held)
            && (!need_shift || shift_held)
    }

    fn parse_evdev_key(tok: &str) -> Option<Key> {
        Some(match tok.trim().to_ascii_lowercase().as_str() {
            "a" => Key::KEY_A,
            "b" => Key::KEY_B,
            "c" => Key::KEY_C,
            "d" => Key::KEY_D,
            "e" => Key::KEY_E,
            "f" => Key::KEY_F,
            "g" => Key::KEY_G,
            "h" => Key::KEY_H,
            "i" => Key::KEY_I,
            "j" => Key::KEY_J,
            "k" => Key::KEY_K,
            "l" => Key::KEY_L,
            "m" => Key::KEY_M,
            "n" => Key::KEY_N,
            "o" => Key::KEY_O,
            "p" => Key::KEY_P,
            "q" => Key::KEY_Q,
            "r" => Key::KEY_R,
            "s" => Key::KEY_S,
            "t" => Key::KEY_T,
            "u" => Key::KEY_U,
            "v" => Key::KEY_V,
            "w" => Key::KEY_W,
            "x" => Key::KEY_X,
            "y" => Key::KEY_Y,
            "z" => Key::KEY_Z,
            "0" => Key::KEY_0,
            "1" => Key::KEY_1,
            "2" => Key::KEY_2,
            "3" => Key::KEY_3,
            "4" => Key::KEY_4,
            "5" => Key::KEY_5,
            "6" => Key::KEY_6,
            "7" => Key::KEY_7,
            "8" => Key::KEY_8,
            "9" => Key::KEY_9,
            "f1" => Key::KEY_F1,
            "f2" => Key::KEY_F2,
            "f3" => Key::KEY_F3,
            "f4" => Key::KEY_F4,
            "f5" => Key::KEY_F5,
            "f6" => Key::KEY_F6,
            "f7" => Key::KEY_F7,
            "f8" => Key::KEY_F8,
            "f9" => Key::KEY_F9,
            "f10" => Key::KEY_F10,
            "f11" => Key::KEY_F11,
            "f12" => Key::KEY_F12,
            "grave" | "`" => Key::KEY_GRAVE,
            "space" => Key::KEY_SPACE,
            "capslock" => Key::KEY_CAPSLOCK,
            "altright" | "ralt" => Key::KEY_RIGHTALT,
            "altleft" | "lalt" => Key::KEY_LEFTALT,
            "ctrlright" | "rctrl" => Key::KEY_RIGHTCTRL,
            "insert" => Key::KEY_INSERT,
            "home" => Key::KEY_HOME,
            "end" => Key::KEY_END,
            "pageup" => Key::KEY_PAGEUP,
            "pagedown" => Key::KEY_PAGEDOWN,
            "mouse4" | "side" => Key::BTN_SIDE,
            "mouse5" | "extra" => Key::BTN_EXTRA,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_commands() {
        assert!(matches!(
            parse_command_line("send-sticker hype_cat"),
            Some(AppCommand::SendSticker(s)) if s == "hype_cat"
        ));
        assert!(matches!(
            parse_command_line("play-sound airhorn"),
            Some(AppCommand::PlaySound(s)) if s == "airhorn"
        ));
        assert!(matches!(
            parse_command_line("quick-bar"),
            Some(AppCommand::ToggleQuickBar)
        ));
        assert!(matches!(
            parse_command_line("toggle-mute"),
            Some(AppCommand::ToggleMute)
        ));
        assert!(parse_command_line("unknown").is_none());
    }
}
