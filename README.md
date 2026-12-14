# TailVoice

Minimal, cross-platform (Linux & Windows) **peer-to-peer gaming voice chat** over **Tailscale** with an **unlimited soundboard**, **stickers**, **squad chat**, and a **click-through corner sticker overlay** on Wayland.

## Features

- **Pure P2P Mesh over Tailscale**: Single UDP port (`47777` by default). Connect to one friend's Tailscale IP or MagicDNS name and mesh gossip auto-connects everyone else in the lobby — zero dedicated server needed.
- **Low-Latency Pure-Rust Voice**: 48 kHz IMA-ADPCM frames (20 ms, self-synchronizing per packet so UDP loss never drifts), Voice Activity Detection (VAD) noise gate with hangover, Push-to-Talk (PTT), per-peer volume, voice mute, and soundboard mute.
- **Unlimited Soundboard**: Loads any `.wav`, `.mp3`, `.ogg`, `.flac`, `.m4a`, or `.aac` from your sounds folder, decodes lazily on first play, supports overlapping playback, and mixes with adjustable local monitor & peer volumes. There is no size limit.
- **Stickers + Corner Overlay**: Supports `.png`, `.jpg`, `.jpeg`, `.webp`, and animated `.gif` (up to 10 MB per sticker). Broadcasts reliably with BLAKE3 hash caching (repeating a sticker sends in a single packet).
  - **Linux (Wayland — KDE Plasma / Hyprland / Sway)**: Native `zwlr_layer_shell_v1` `Layer::Overlay` surface — **click-through** and **never steals focus** from games.
  - **Windows / X11**: Received stickers are shown inline in the chat timeline (the separate native overlay is Wayland-only right now).
- **Music Queue**: Queue `.wav`/`.mp3`/`.ogg`/`.flac`/`.m4a`/`.aac`/`.opus` tracks from the Music tab (or add files with *Add music files*). Tracks are decoded whole, played live to connected peers through the soundboard stream, and auto-advance through the *Up next* queue (with per-track remove, Skip, and Stop). The music volume slider sends `{ volume }`, applies live (debounced) locally and to peers, and is clamped to 0–200%.
- **Emoji in Chat**: A composer emoji picker (smiley button) inserts Unicode emoji that travel as plain text; chats render them as **Twemoji** images when the official Twemoji SVGs are present in `ui/twemoji/` (filenames are hyphenated codepoints, e.g. `1f600.svg`, plus `-fe0f`-stripped variants), and automatically fall back to your system's native emoji otherwise — emoji-only messages render large. No emoji CDN requests are made at runtime.
- **Squad Chat + File Hosting**: A Discord-style chat timeline with text, stickers, images, and files of **any size**, streamed peer-to-peer in throttled UDP chunks without buffering the whole file in memory. Use **Host file** (the `+` button in the composer) to send any file to connected peers: recipients automatically download it into their media folder and can open it or use *Save a copy…* on any received file/image to save it wherever they like.
- **Local Chat History**: Messages are stored as JSON-lines per squad under your app-data `chat/` folder, so history survives restarts and works offline.
- **Auto-Sync Inventory**: When someone joins, TailVoice exchanges a hashed inventory and only transfers missing sounds/stickers. Both auto-sync directions are toggleable in Settings.
- **Modern, Themeable UI**: Built with `iced` (wgpu). Choose between Discord, Midnight, Catppuccin Mocha, Tokyo Night, Nord, Dracula, Gruvbox, Oxocarbon, and Light themes; the choice is saved automatically.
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

## Releases

GitHub Actions builds Linux and Windows binaries and publishes them to a GitHub Release.
Bump `version` in `Cargo.toml` and `tauri.conf.json`, commit, push, then run:

```bash
./scripts/release.sh            # uses the version from Cargo.toml
./scripts/release.sh 0.1.1      # or choose a version explicitly
```

CI produces `tailvoice-linux-x86_64.tar.gz` and `tailvoice-windows-x86_64.zip`.
The script requires the [GitHub CLI](https://cli.github.com/) (`gh auth login`) and a clean,
pushed working tree. It waits for the workflow and prints the release URL.

To build only the current machine without publishing (Windows builds must run on Windows):

```bash
./scripts/release.sh --local
```

Use `--publish-local` to build and upload a single-platform release directly from a clean host.

## CLI Commands (for in-game shortcuts)

```bash
tailvoice quick-bar
tailvoice send-sticker <name>
tailvoice play-sound <name>
tailvoice stop-sounds
tailvoice toggle-mute
tailvoice toggle-deafen
```
