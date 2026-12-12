# TailVoice

Minimal, cross-platform (Linux & Windows) **peer-to-peer gaming voice chat** over **Tailscale** with an **unlimited soundboard**, **stickers**, and a **click-through corner sticker overlay**.

## Features

- **Pure P2P Mesh over Tailscale**: Single UDP port (`47777` by default). Connect to one friend's Tailscale IP or MagicDNS name and mesh gossip auto-connects everyone else in the lobby — zero dedicated server needed.
- **Low-Latency Pure-Rust Voice**: 48 kHz IMA-ADPCM frames (20 ms, self-synchronizing per packet so UDP loss never drifts), Voice Activity Detection (VAD) noise gate with hangover, Push-to-Talk (PTT), per-peer volume, voice mute, and soundboard mute.
- **Unlimited Soundboard**: Loads any `.wav`, `.mp3`, `.ogg`, `.flac`, `.m4a`, or `.aac` from your sounds folder, decodes lazily on first play, supports overlapping playback, and mixes with adjustable local monitor & peer volumes.
- **Stickers + Corner Overlay**: Supports `.png`, `.jpg`, `.webp`, and animated `.gif`. Broadcasts reliably with BLAKE3 hash caching (repeating a sticker sends in a single packet).
  - **Linux (Wayland — KDE Plasma / Hyprland / Sway)**: Native `zwlr_layer_shell_v1` `Layer::Overlay` surface — **click-through** and **never steals focus** from games.
  - **Windows / X11**: Transparent, always-on-top, mouse-passthrough corner viewport.
- **In-Game Triggers**:
  - Windows / X11 global hotkeys built in.
  - Linux Wayland:
    1. Bind `tailvoice quick-bar`, `tailvoice send-sticker <name>`, or `tailvoice play-sound <name>` in **KDE System Settings -> Shortcuts -> Add Command** (works in every fullscreen/borderless game).
    2. Or add your user to the `input` group (`sudo usermod -aG input $USER`, then log out/in) to enable direct `evdev` global hotkeys and Push-to-Talk (`AltRight`, `F8`, `Mouse4`, `Mouse5`, etc.) even inside fullscreen Proton/Steam games.

## Build & Run

```bash
cargo build --release
./target/release/tailvoice
```

On Windows:

```powershell
cargo build --release
.\target\release\tailvoice.exe
```

## CLI Commands (for in-game shortcuts)

```bash
tailvoice quick-bar
tailvoice send-sticker <name>
tailvoice play-sound <name>
tailvoice stop-sounds
tailvoice toggle-mute
tailvoice toggle-deafen
```
