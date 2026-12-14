use crate::audio::{AudioShared, OutboundAudio};
use crate::config::DEFAULT_PORT;
use crate::media::{DecodedSticker, MediaLibrary};
use crate::protocol::{FileKind, Packet, PeerGossipEntry, FILE_CHUNK_SIZE, MAX_STICKER_BYTES};
use crossbeam_channel::{Receiver, Sender};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct PeerInfo {
    pub addr: SocketAddr,
    pub name: String,
    pub connected: bool,
    /// Latest application-level round-trip time in milliseconds.
    pub rtt_ms: Option<u32>,
    /// Milliseconds since the last packet from this peer, when known.
    pub last_seen_ms: Option<u64>,
    pub screen_sharing: bool,
    pub screen_video: bool,
    pub screen_width: u16,
    pub screen_height: u16,
    /// Files this peer hosts in the Files tab: (relative name, size).
    pub hosted: Vec<(String, u64)>,
}

/// One file we host for peers to download (Files tab).
#[derive(Clone, Debug)]
pub struct HostedFileEntry {
    /// Relative path shown to peers, '/'-separated (e.g. "mods/foo/bar.zip").
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
}

pub struct AutoSync {
    pub stickers: AtomicBool,
    pub sounds: AtomicBool,
}

impl AutoSync {
    pub fn new(stickers: bool, sounds: bool) -> Arc<Self> {
        Arc::new(Self {
            stickers: AtomicBool::new(stickers),
            sounds: AtomicBool::new(sounds),
        })
    }

    fn enabled_for(&self, kind: FileKind) -> bool {
        match kind {
            FileKind::Sticker => self.stickers.load(Ordering::Relaxed),
            FileKind::Sound => self.sounds.load(Ordering::Relaxed),
            FileKind::ChatMedia => false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum NetCommand {
    ConnectPeer {
        addr_str: String,
        manual: bool,
    },
    SwitchGroupPeers(Vec<String>),
    DisconnectAll,
    RemovePeer {
        addr: SocketAddr,
    },
    SetDisplayName(String),
    SendChat(String),
    ShareFile {
        kind: FileKind,
        name: String,
        ext: String,
        bytes: Vec<u8>,
    },
    ShareFileFromPath {
        kind: FileKind,
        name: String,
        ext: String,
        path: PathBuf,
    },
    BroadcastInventory,
    PingPeer {
        addr: SocketAddr,
    },
    /// Broadcast screenshot presence (also remembered for late joiners).
    SetScreenState {
        sharing: bool,
        video: bool,
        width: u16,
        height: u16,
    },
    /// One encoded H.264 access unit to fragment out to connected peers.
    ScreenShareFrame {
        au: Vec<u8>,
        width: u16,
        height: u16,
        keyframe: bool,
    },
    /// Replace the set of files we host for peers (Files tab) and advertise it.
    SetHostedFiles(Vec<HostedFileEntry>),
    /// Ask one peer to send us one of its hosted files.
    RequestHostedFile { addr: SocketAddr, name: String },
    /// Broadcast a group-music transport command.
    SendMusicControl {
        seq: u64,
        action: u8,
        video_id: String,
        title: String,
        position_ms: u64,
        duration_ms: u64,
        sent_at_ms: u64,
    },
}

#[derive(Clone, Debug)]
pub struct ReceivedStickerEvent {
    pub sender_name: String,
    pub sticker: DecodedSticker,
}

#[derive(Clone, Debug)]
pub struct ReceivedChatEvent {
    pub sender_name: String,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct ReceivedScreenFrame {
    pub addr: SocketAddr,
    pub sender_name: String,
    pub au: Vec<u8>,
    pub width: u16,
    pub height: u16,
    pub keyframe: bool,
}

#[derive(Clone, Debug)]
pub struct ReceivedMusicEvent {
    pub addr: SocketAddr,
    pub sender_name: String,
    pub seq: u64,
    pub action: u8,
    pub video_id: String,
    pub title: String,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub sent_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct ReceivedMediaEvent {
    pub sender_name: String,
    pub kind: FileKind,
    pub name: String,
    pub ext: String,
    pub path: PathBuf,
    pub size: u64,
    #[allow(dead_code)]
    pub hash: [u8; 32],
}

struct OutboundChatJob {
    msg_id: u64,
    text: String,
    pending_peers: HashSet<SocketAddr>,
    created_at: Instant,
    last_tx: Instant,
    retries: u8,
}

struct PeerRecord {
    addr: SocketAddr,
    name: String,
    connected: bool,
    manual: bool,
    last_seen: Option<Instant>,
    last_hello_sent: Instant,
    inventory_sent: bool,
    pending_ping: Option<(u64, Instant)>,
    rtt_ms: Option<u32>,
    last_ping_at: Option<Instant>,
    screen_sharing: bool,
    screen_video: bool,
    screen_width: u16,
    screen_height: u16,
}

struct PartialScreenFrame {
    chunks: Vec<Option<Vec<u8>>>,
    received: usize,
    total: u16,
    width: u16,
    height: u16,
    keyframe: bool,
    started: Instant,
}

enum OutboundSource {
    Bytes(Arc<Vec<u8>>),
    File { file: Arc<File>, len: u64 },
}

impl OutboundSource {
    fn len(&self) -> u64 {
        match self {
            OutboundSource::Bytes(bytes) => bytes.len() as u64,
            OutboundSource::File { len, .. } => *len,
        }
    }

    fn read_chunk(&self, chunk_idx: u32) -> Option<Vec<u8>> {
        let start = chunk_idx as u64 * FILE_CHUNK_SIZE as u64;
        let len = self.len();
        if start >= len {
            return None;
        }
        let size = (FILE_CHUNK_SIZE as u64).min(len - start) as usize;
        match self {
            OutboundSource::Bytes(bytes) => {
                let start = start as usize;
                Some(bytes[start..start + size].to_vec())
            }
            OutboundSource::File { file, .. } => {
                let mut buf = vec![0u8; size];
                read_exact_at(file, &mut buf, start).ok()?;
                Some(buf)
            }
        }
    }
}

enum PreparedSource {
    Bytes(Arc<Vec<u8>>),
    Path(PathBuf),
}

struct OutboundFileJob {
    hash: [u8; 32],
    kind: FileKind,
    label: String,
    ext: String,
    source: OutboundSource,
    total_chunks: u32,
    /// Per peer: set of unacked chunk indices.
    pending_by_peer: HashMap<SocketAddr, HashSet<u32>>,
    created_at: Instant,
    last_tx: Instant,
    last_announce: Instant,
    announce: bool,
}

struct InboundFileJob {
    sender_addr: SocketAddr,
    hash: [u8; 32],
    kind: FileKind,
    total_bytes: u64,
    total_chunks: u32,
    ext: String,
    label: String,
    file: File,
    temp_path: PathBuf,
    received: Vec<bool>,
    received_count: u32,
    created_at: Instant,
    /// True when the transfer was announced (a real chat/sticker send), false
    /// when it was requested through the auto-sync inventory.
    from_announce: bool,
}

struct PreparedFile {
    hash: [u8; 32],
    kind: FileKind,
    label: String,
    ext: String,
    source: PreparedSource,
    len: u64,
    targets: Vec<SocketAddr>,
    announce: bool,
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let read = file.read_at(buf, offset)?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
        }
        buf = &mut buf[read..];
        offset += read as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let read = file.seek_read(buf, offset)?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
        }
        buf = &mut buf[read..];
        offset += read as u64;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

#[cfg(unix)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let written = file.write_at(buf, offset)?;
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let written = file.seek_write(buf, offset)?;
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(buf)
}

/// Split a hosted relative path into (label-without-ext, ext) for the
/// FileAnnounce wire format, keeping folder components in the label.
fn split_label_ext(rel: &str) -> (String, String) {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    match base.rfind('.') {
        Some(dot) if dot > 0 && dot < base.len() - 1 => {
            let stem_end = rel.len() - (base.len() - dot);
            (rel[..stem_end].to_string(), base[dot + 1..].to_string())
        }
        _ => (rel.to_string(), String::new()),
    }
}

fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    use std::io::Read;
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(*hasher.finalize().as_bytes())
}

pub struct NetworkHandle {
    pub cmd_tx: Sender<NetCommand>,
    pub peers_snapshot: Arc<Mutex<Vec<PeerInfo>>>,
    pub tailscale_ip: Option<String>,
    pub bound_port: u16,
    pub bind_error: Option<String>,
}

pub fn detect_tailscale_ip() -> Option<String> {
    let out = Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToString::to_string)
}

pub fn resolve_peer_addr(input: &str) -> Result<SocketAddr, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Empty address".into());
    }
    let with_port = if trimmed.contains(':') && !trimmed.starts_with('[') {
        // Could be IPv4:port or hostname:port; check if it's bare IPv6 without port
        if trimmed.matches(':').count() > 1 {
            format!("[{trimmed}]:{DEFAULT_PORT}")
        } else {
            trimmed.to_string()
        }
    } else if trimmed.starts_with('[') && !trimmed.contains("]:") {
        format!("{trimmed}:{DEFAULT_PORT}")
    } else {
        format!("{trimmed}:{DEFAULT_PORT}")
    };

    with_port
        .to_socket_addrs()
        .map_err(|e| format!("Could not resolve '{trimmed}': {e}"))?
        .next()
        .ok_or_else(|| format!("No IP address resolved for '{trimmed}'"))
}

#[allow(clippy::too_many_arguments)]
pub fn start_network(
    listen_port: u16,
    initial_name: String,
    initial_peers: Vec<String>,
    audio: Arc<AudioShared>,
    media: Arc<MediaLibrary>,
    audio_out_rx: Receiver<OutboundAudio>,
    sticker_rx_tx: Sender<ReceivedStickerEvent>,
    chat_rx_tx: Sender<ReceivedChatEvent>,
    media_rx_tx: Sender<ReceivedMediaEvent>,
    screen_rx_tx: Sender<ReceivedScreenFrame>,
    music_rx_tx: Sender<ReceivedMusicEvent>,
    auto_sync: Arc<AutoSync>,
) -> NetworkHandle {
    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<NetCommand>();
    let peers_snapshot = Arc::new(Mutex::new(Vec::new()));
    let tailscale_ip = detect_tailscale_ip();

    let bind_addr = format!("0.0.0.0:{listen_port}");
    let socket = match UdpSocket::bind(&bind_addr) {
        Ok(s) => s,
        Err(e) => {
            return NetworkHandle {
                cmd_tx,
                peers_snapshot,
                tailscale_ip,
                bound_port: listen_port,
                bind_error: Some(format!("Failed to bind UDP {bind_addr}: {e}")),
            };
        }
    };
    let _ = socket.set_nonblocking(true);
    let actual_port = socket.local_addr().map(|a| a.port()).unwrap_or(listen_port);

    let (prepared_tx, prepared_rx) = crossbeam_channel::unbounded::<PreparedFile>();

    let snapshot_clone = Arc::clone(&peers_snapshot);
    thread::Builder::new()
        .name("p2p-mesh".into())
        .spawn(move || {
            let mesh = Mesh {
                socket,
                display_name: initial_name,
                peers: HashMap::new(),
                audio,
                media,
                audio_out_rx,
                cmd_rx,
                sticker_rx_tx,
                chat_rx_tx,
                media_rx_tx,
                screen_rx_tx,
                music_rx_tx,
                partial_frames: HashMap::new(),
                next_frame_id: 1,
                my_screen_sharing: false,
                my_screen_video: false,
                my_screen_width: 0,
                my_screen_height: 0,
                peers_snapshot: snapshot_clone,
                my_hosted: Vec::new(),
                peer_hosted: HashMap::new(),
                peer_hosted_partial: HashMap::new(),
                auto_sync,
                outbound_files: HashMap::new(),
                inbound_files: HashMap::new(),
                outbound_chats: HashMap::new(),
                seen_chats: HashMap::new(),
                next_chat_id: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(1),
                prepared_tx,
                prepared_rx,
                loading_hashes: HashSet::new(),
                next_ping_nonce: 1,
            };
            mesh.run(initial_peers);
        })
        .expect("spawn p2p-mesh");

    NetworkHandle {
        cmd_tx,
        peers_snapshot,
        tailscale_ip,
        bound_port: actual_port,
        bind_error: None,
    }
}

struct Mesh {
    socket: UdpSocket,
    display_name: String,
    peers: HashMap<SocketAddr, PeerRecord>,
    audio: Arc<AudioShared>,
    media: Arc<MediaLibrary>,
    audio_out_rx: Receiver<OutboundAudio>,
    cmd_rx: Receiver<NetCommand>,
    sticker_rx_tx: Sender<ReceivedStickerEvent>,
    chat_rx_tx: Sender<ReceivedChatEvent>,
    media_rx_tx: Sender<ReceivedMediaEvent>,
    screen_rx_tx: Sender<ReceivedScreenFrame>,
    music_rx_tx: Sender<ReceivedMusicEvent>,
    partial_frames: HashMap<(SocketAddr, u32), PartialScreenFrame>,
    next_frame_id: u32,
    my_screen_sharing: bool,
    my_screen_video: bool,
    my_screen_width: u16,
    my_screen_height: u16,
    peers_snapshot: Arc<Mutex<Vec<PeerInfo>>>,
    my_hosted: Vec<HostedFileEntry>,
    peer_hosted: HashMap<SocketAddr, Vec<(String, u64)>>,
    peer_hosted_partial: HashMap<SocketAddr, Vec<(String, u64)>>,
    auto_sync: Arc<AutoSync>,
    outbound_files: HashMap<[u8; 32], OutboundFileJob>,
    inbound_files: HashMap<([u8; 32], SocketAddr), InboundFileJob>,
    outbound_chats: HashMap<u64, OutboundChatJob>,
    seen_chats: HashMap<(SocketAddr, u64), Instant>,
    next_chat_id: u64,
    prepared_tx: Sender<PreparedFile>,
    prepared_rx: Receiver<PreparedFile>,
    loading_hashes: HashSet<[u8; 32]>,
    next_ping_nonce: u64,
}

impl Mesh {
    fn run(mut self, initial_peers: Vec<String>) {
        for p in initial_peers {
            if let Ok(addr) = resolve_peer_addr(&p) {
                self.peers.insert(
                    addr,
                    PeerRecord {
                        addr,
                        name: p,
                        connected: false,
                        manual: true,
                        last_seen: None,
                        last_hello_sent: Instant::now() - Duration::from_secs(10),
                        inventory_sent: false,
                        pending_ping: None,
                        rtt_ms: None,
                        last_ping_at: None,
                                screen_sharing: false,
                                screen_video: false,
                                screen_width: 0,
                                screen_height: 0,
                    },
                );
            }
        }

        let mut recv_buf = [0u8; 65_535];
        let mut last_gossip = Instant::now();
        let mut last_snapshot = Instant::now();

        loop {
            let mut did_work = false;

            while let Ok(cmd) = self.cmd_rx.try_recv() {
                did_work = true;
                self.handle_command(cmd);
            }

            while let Ok(prepared) = self.prepared_rx.try_recv() {
                did_work = true;
                self.loading_hashes.remove(&prepared.hash);
                self.start_outbound(prepared);
            }

            while let Ok(out_audio) = self.audio_out_rx.try_recv() {
                did_work = true;
                if self.peers.values().any(|p| p.connected) {
                    let bytes = Packet::Audio {
                        kind: out_audio.kind,
                        seq: out_audio.seq,
                        adpcm: out_audio.adpcm,
                    }
                    .encode();
                    for p in self.peers.values() {
                        if p.connected {
                            let _ = self.socket.send_to(&bytes, p.addr);
                        }
                    }
                }
            }

            loop {
                match self.socket.recv_from(&mut recv_buf) {
                    Ok((len, src)) => {
                        did_work = true;
                        if let Some(pkt) = Packet::decode(&recv_buf[..len]) {
                            self.handle_packet(src, pkt);
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }

            let now = Instant::now();
            self.tick_transfers(now);
            self.tick_chats(now);
            self.tick_peers(now, &mut last_gossip);
            self.publish_snapshot(now, &mut last_snapshot);

            if !did_work {
                thread::sleep(Duration::from_millis(4));
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn handle_command(&mut self, cmd: NetCommand) {
        match cmd {
            NetCommand::ConnectPeer { addr_str, manual } => {
                if let Ok(addr) = resolve_peer_addr(&addr_str) {
                    let rec = self.peers.entry(addr).or_insert_with(|| PeerRecord {
                        addr,
                        name: addr_str.clone(),
                        connected: false,
                        manual,
                        last_seen: None,
                        last_hello_sent: Instant::now() - Duration::from_secs(10),
                        inventory_sent: false,
                        pending_ping: None,
                        rtt_ms: None,
                        last_ping_at: None,
                                screen_sharing: false,
                                screen_video: false,
                                screen_width: 0,
                                screen_height: 0,
                    });
                    if manual {
                        rec.manual = true;
                    }
                    let pkt = Packet::Hello {
                        name: self.display_name.clone(),
                    }
                    .encode();
                    let _ = self.socket.send_to(&pkt, addr);
                    rec.last_hello_sent = Instant::now();
                }
            }
            NetCommand::SwitchGroupPeers(addrs) => {
                self.peers.clear();
                let hello = Packet::Hello {
                    name: self.display_name.clone(),
                }
                .encode();
                for addr_str in addrs {
                    if let Ok(addr) = resolve_peer_addr(&addr_str) {
                        let _ = self.socket.send_to(&hello, addr);
                        self.peers.insert(
                            addr,
                            PeerRecord {
                                addr,
                                name: addr_str,
                                connected: false,
                                manual: true,
                                last_seen: None,
                                last_hello_sent: Instant::now(),
                                inventory_sent: false,
                                pending_ping: None,
                                rtt_ms: None,
                                last_ping_at: None,
                                screen_sharing: false,
                                screen_video: false,
                                screen_width: 0,
                                screen_height: 0,
                            },
                        );
                    }
                }
            }
            NetCommand::DisconnectAll => {
                self.peers.clear();
                self.outbound_files.clear();
                self.clear_inbound();
            }
            NetCommand::RemovePeer { addr } => {
                self.peers.remove(&addr);
            }
            NetCommand::SetDisplayName(name) => {
                self.display_name = name;
                let pkt = Packet::Hello {
                    name: self.display_name.clone(),
                }
                .encode();
                for addr in self.peers.keys() {
                    let _ = self.socket.send_to(&pkt, addr);
                }
            }
            NetCommand::SendChat(text) => {
                let msg_id = self.next_chat_id;
                self.next_chat_id = self.next_chat_id.wrapping_add(1);
                let pkt = Packet::Chat {
                    msg_id,
                    text: text.clone(),
                }
                .encode();
                let mut pending_peers = HashSet::new();
                for p in self.peers.values() {
                    if p.connected {
                        let _ = self.socket.send_to(&pkt, p.addr);
                        pending_peers.insert(p.addr);
                    }
                }
                if !pending_peers.is_empty() {
                    self.outbound_chats.insert(
                        msg_id,
                        OutboundChatJob {
                            msg_id,
                            text,
                            pending_peers,
                            created_at: Instant::now(),
                            last_tx: Instant::now(),
                            retries: 0,
                        },
                    );
                }
            }
            NetCommand::ShareFile {
                kind,
                name,
                ext,
                bytes,
            } => {
                let len = bytes.len() as u64;
                let hash = *blake3::hash(&bytes).as_bytes();
                self.start_outbound(PreparedFile {
                    hash,
                    kind,
                    label: name,
                    ext,
                    source: PreparedSource::Bytes(Arc::new(bytes)),
                    len,
                    targets: Vec::new(),
                    announce: true,
                });
            }
            NetCommand::ShareFileFromPath {
                kind,
                name,
                ext,
                path,
            } => {
                let tx = self.prepared_tx.clone();
                thread::Builder::new()
                    .name("file-hasher".into())
                    .spawn(move || {
                        let Ok(meta) = std::fs::metadata(&path) else {
                            return;
                        };
                        if !meta.is_file() {
                            return;
                        }
                        let Ok(hash) = hash_file(&path) else {
                            return;
                        };
                        let _ = tx.send(PreparedFile {
                            hash,
                            kind,
                            label: name,
                            ext,
                            source: PreparedSource::Path(path),
                            len: meta.len(),
                            targets: Vec::new(),
                            announce: true,
                        });
                    })
                    .ok();
            }
            NetCommand::BroadcastInventory => {
                for addr in self
                    .peers
                    .values()
                    .filter(|p| p.connected)
                    .map(|p| p.addr)
                    .collect::<Vec<_>>()
                {
                    self.send_inventory(addr);
                }
            }
            NetCommand::PingPeer { addr } => {
                self.send_ping(addr);
            }
            NetCommand::SetScreenState {
                sharing,
                video,
                width,
                height,
            } => {
                self.my_screen_sharing = sharing;
                self.my_screen_video = video;
                self.my_screen_width = width;
                self.my_screen_height = height;
                self.broadcast_screen_state();
            }
            NetCommand::ScreenShareFrame {
                au,
                width,
                height,
                keyframe,
            } => {
                if au.len() > 4_000_000 {
                    return;
                }
                self.next_frame_id = self.next_frame_id.wrapping_add(1).max(1);
                let frame_id = self.next_frame_id;
                let chunks: Vec<&[u8]> = au.chunks(1100).collect();
                let total = chunks.len().max(1) as u16;
                for (idx, chunk) in chunks.iter().enumerate() {
                    let bytes = Packet::ScreenFrame {
                        frame_id,
                        chunk_idx: idx as u16,
                        total_chunks: total,
                        keyframe,
                        width,
                        height,
                        data: chunk.to_vec(),
                    }
                    .encode();
                    for p in self.peers.values() {
                        if p.connected {
                            let _ = self.socket.send_to(&bytes, p.addr);
                        }
                    }
                }
            }
            NetCommand::SetHostedFiles(files) => {
                self.my_hosted = files;
                let targets: Vec<SocketAddr> = self
                    .peers
                    .values()
                    .filter(|p| p.connected)
                    .map(|p| p.addr)
                    .collect();
                for addr in targets {
                    self.send_hosted_advert(addr);
                }
            }
            NetCommand::RequestHostedFile { addr, name } => {
                let pkt = Packet::HostDownloadRequest { name }.encode();
                let _ = self.socket.send_to(&pkt, addr);
            }
            NetCommand::SendMusicControl {
                seq,
                action,
                video_id,
                title,
                position_ms,
                duration_ms,
                sent_at_ms,
            } => {
                let bytes = Packet::MusicControl {
                    seq,
                    action,
                    video_id,
                    title,
                    position_ms,
                    duration_ms,
                    sent_at_ms,
                }
                .encode();
                for p in self.peers.values() {
                    if p.connected {
                        let _ = self.socket.send_to(&bytes, p.addr);
                    }
                }
            }
        }
    }

    /// Send our hosted-file catalog to one peer, batched (100/packet).
    fn send_hosted_advert(&self, addr: SocketAddr) {
        let files: Vec<(String, u64)> =
            self.my_hosted.iter().map(|f| (f.name.clone(), f.size)).collect();
        if files.is_empty() {
            let pkt = Packet::HostedFiles { files: Vec::new(), complete: true }.encode();
            let _ = self.socket.send_to(&pkt, addr);
            return;
        }
        let mut start = 0;
        while start < files.len() {
            let end = (start + 100).min(files.len());
            let pkt = Packet::HostedFiles {
                files: files[start..end].to_vec(),
                complete: end == files.len(),
            }
            .encode();
            let _ = self.socket.send_to(&pkt, addr);
            start = end;
        }
    }

    fn broadcast_screen_state(&self) {
        let bytes = Packet::ScreenState {
            sharing: self.my_screen_sharing,
            video: self.my_screen_video,
            width: self.my_screen_width,
            height: self.my_screen_height,
        }
        .encode();
        for p in self.peers.values() {
            if p.connected {
                let _ = self.socket.send_to(&bytes, p.addr);
            }
        }
    }

    fn send_my_screen_state(&self, addr: SocketAddr) {
        if !self.my_screen_sharing {
            return;
        }
        let bytes = Packet::ScreenState {
            sharing: true,
            video: self.my_screen_video,
            width: self.my_screen_width,
            height: self.my_screen_height,
        }
        .encode();
        let _ = self.socket.send_to(&bytes, addr);
    }

    fn send_ping(&mut self, addr: SocketAddr) {
        let Some(rec) = self.peers.get_mut(&addr) else {
            return;
        };
        let nonce = self.next_ping_nonce;
        self.next_ping_nonce = self.next_ping_nonce.wrapping_add(1);
        let pkt = Packet::Ping { nonce }.encode();
        let sent_at = Instant::now();
        if self.socket.send_to(&pkt, addr).is_ok() {
            rec.pending_ping = Some((nonce, sent_at));
            rec.last_ping_at = Some(sent_at);
        }
    }

    fn start_outbound(&mut self, prepared: PreparedFile) {
        let source = match prepared.source {
            PreparedSource::Bytes(bytes) => OutboundSource::Bytes(bytes),
            PreparedSource::Path(path) => match File::open(&path) {
                Ok(file) => OutboundSource::File {
                    file: Arc::new(file),
                    len: prepared.len,
                },
                Err(_) => return,
            },
        };
        let total_chunks = source.len().div_ceil(FILE_CHUNK_SIZE as u64).max(1) as u32;
        let now = Instant::now();
        {
            let job = self
                .outbound_files
                .entry(prepared.hash)
                .or_insert_with(|| OutboundFileJob {
                    hash: prepared.hash,
                    kind: prepared.kind,
                    label: prepared.label.clone(),
                    ext: prepared.ext.clone(),
                    source,
                    total_chunks,
                    pending_by_peer: HashMap::new(),
                    created_at: now,
                    last_tx: now,
                    last_announce: now - Duration::from_secs(1),
                    announce: prepared.announce,
                });
            job.announce |= prepared.announce;
            job.kind = prepared.kind;
            job.label = prepared.label.clone();
            job.ext = prepared.ext.clone();

            for target in prepared.targets {
                job.pending_by_peer
                    .entry(target)
                    .or_default()
                    .extend(0..total_chunks);
            }
        }

        if prepared.announce {
            self.announce_file(
                prepared.hash,
                prepared.kind,
                prepared.len,
                total_chunks,
                &prepared.ext,
                &prepared.label,
            );
        }
    }

    fn announce_file(
        &mut self,
        hash: [u8; 32],
        kind: FileKind,
        total_bytes: u64,
        total_chunks: u32,
        ext: &str,
        label: &str,
    ) {
        let announce = Packet::FileAnnounce {
            hash,
            kind,
            total_bytes,
            total_chunks,
            ext: ext.to_string(),
            label: label.to_string(),
        }
        .encode();
        // Announce to known addresses, including manual peers that have not
        // completed the handshake yet. This makes sticker/media sends resilient
        // to a dropped hello or a peer that just came online.
        for addr in self.peers.values().map(|p| p.addr).collect::<Vec<_>>() {
            let _ = self.socket.send_to(&announce, addr);
        }
        if let Some(job) = self.outbound_files.get_mut(&hash) {
            job.last_announce = Instant::now();
        }
    }

    fn handle_packet(&mut self, src: SocketAddr, pkt: Packet) {
        let now = Instant::now();
        match pkt {
            Packet::Hello { name } => {
                let was_connected = self.peers.get(&src).map(|p| p.connected).unwrap_or(false);
                let rec = self.peers.entry(src).or_insert_with(|| PeerRecord {
                    addr: src,
                    name: name.clone(),
                    connected: true,
                    manual: false,
                    last_seen: Some(now),
                    last_hello_sent: now,
                    inventory_sent: false,
                    pending_ping: None,
                    rtt_ms: None,
                    last_ping_at: None,
                                screen_sharing: false,
                                screen_video: false,
                                screen_width: 0,
                                screen_height: 0,
                });
                rec.name = if name.is_empty() {
                    src.to_string()
                } else {
                    name
                };
                rec.connected = true;
                rec.last_seen = Some(now);
                if !was_connected {
                    rec.inventory_sent = false;
                }
                let ack = Packet::HelloAck {
                    name: self.display_name.clone(),
                }
                .encode();
                let _ = self.socket.send_to(&ack, src);
                self.send_my_screen_state(src);
                if !was_connected {
                    self.maybe_send_inventory(src);
                }
            }
            Packet::HelloAck { name } => {
                let was_connected = self.peers.get(&src).map(|p| p.connected).unwrap_or(false);
                if let Some(rec) = self.peers.get_mut(&src) {
                    if !name.is_empty() {
                        rec.name = name;
                    }
                    rec.connected = true;
                    rec.last_seen = Some(now);
                    if !was_connected {
                        rec.inventory_sent = false;
                    }
                }
                if !was_connected {
                    self.send_my_screen_state(src);
                    self.maybe_send_inventory(src);
                }
            }
            Packet::PeerList { peers: gossiped } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                }
                let local_port = self
                    .socket
                    .local_addr()
                    .map(|a| a.port())
                    .unwrap_or(DEFAULT_PORT);
                for entry in gossiped {
                    if entry.addr == src {
                        continue;
                    }
                    if entry.addr.ip().is_loopback() && entry.addr.port() == local_port {
                        continue;
                    }
                    if !self.peers.contains_key(&entry.addr) {
                        self.peers.insert(
                            entry.addr,
                            PeerRecord {
                                addr: entry.addr,
                                name: entry.name,
                                connected: false,
                                manual: false,
                                last_seen: None,
                                last_hello_sent: now,
                                inventory_sent: false,
                                pending_ping: None,
                                rtt_ms: None,
                                last_ping_at: None,
                                screen_sharing: false,
                                screen_video: false,
                                screen_width: 0,
                                screen_height: 0,
                            },
                        );
                        let hello = Packet::Hello {
                            name: self.display_name.clone(),
                        }
                        .encode();
                        let _ = self.socket.send_to(&hello, entry.addr);
                    }
                }
            }
            Packet::Audio {
                kind,
                seq: _,
                adpcm,
            } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                }
                self.audio.push_remote_audio(src, kind, &adpcm);
            }
            Packet::FileAnnounce {
                hash,
                kind,
                total_bytes,
                total_chunks,
                ext,
                label,
            } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                }
                self.handle_announce(src, hash, kind, total_bytes, total_chunks, ext, label, now);
            }
            Packet::FileHave { hash, need_data } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                }
                self.handle_have(src, hash, need_data);
            }
            Packet::FileChunk {
                hash,
                chunk_idx,
                total_chunks: _,
                data,
            } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                }
                self.handle_chunk(src, hash, chunk_idx, data, now);
            }
            Packet::FileChunkAck { hash, chunk_idx } => {
                if let Some(job) = self.outbound_files.get_mut(&hash) {
                    if let Some(missing) = job.pending_by_peer.get_mut(&src) {
                        missing.remove(&chunk_idx);
                        if missing.is_empty() {
                            job.pending_by_peer.remove(&src);
                        }
                    }
                }
            }
            Packet::Ping { nonce } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                }
                let pong = Packet::Pong { nonce }.encode();
                let _ = self.socket.send_to(&pong, src);
            }
            Packet::Pong { nonce } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                    if let Some((pending, sent_at)) = rec.pending_ping {
                        if pending == nonce {
                            rec.rtt_ms = Some(
                                now.duration_since(sent_at)
                                    .as_millis()
                                    .min(u32::MAX as u128) as u32,
                            );
                            rec.pending_ping = None;
                        }
                    }
                }
            }
            Packet::Chat { msg_id, text } => {
                let ack = Packet::ChatAck { msg_id }.encode();
                let _ = self.socket.send_to(&ack, src);
                if !self.seen_chats.contains_key(&(src, msg_id)) {
                    self.seen_chats.insert((src, msg_id), now);
                    let sender_name = self.peer_name(src);
                    let _ = self
                        .chat_rx_tx
                        .send(ReceivedChatEvent { sender_name, text });
                }
            }
            Packet::ChatAck { msg_id } => {
                if let Some(job) = self.outbound_chats.get_mut(&msg_id) {
                    job.pending_peers.remove(&src);
                }
            }
            Packet::ScreenState {
                sharing,
                video,
                width,
                height,
            } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                    rec.screen_sharing = sharing;
                    rec.screen_video = video;
                    if width > 0 {
                        rec.screen_width = width;
                    }
                    if height > 0 {
                        rec.screen_height = height;
                    }
                }
            }
            Packet::ScreenFrame {
                frame_id,
                chunk_idx,
                total_chunks,
                keyframe,
                width,
                height,
                data,
            } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                    rec.screen_width = width;
                    rec.screen_height = height;
                }
                self.handle_screen_fragment(
                    src, frame_id, chunk_idx, total_chunks, keyframe, width, height, data,
                );
            }
            Packet::HostedFiles { files, complete } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                }
                if complete && files.is_empty() && !self.peer_hosted_partial.contains_key(&src) {
                    self.peer_hosted.insert(src, Vec::new());
                } else {
                    let buf = self.peer_hosted_partial.entry(src).or_default();
                    buf.extend(files);
                    if complete {
                        let full = self.peer_hosted_partial.remove(&src).unwrap_or_default();
                        self.peer_hosted.insert(src, full);
                    }
                }
            }
            Packet::HostDownloadRequest { name } => {
                if let Some(entry) = self.my_hosted.iter().find(|f| f.name == name).cloned() {
                    let path = entry.path.clone();
                    let (label, ext) = split_label_ext(&entry.name);
                    let tx = self.prepared_tx.clone();
                    std::thread::Builder::new()
                        .name("hosted-file-hasher".into())
                        .spawn(move || {
                            let Ok(meta) = std::fs::metadata(&path) else { return };
                            if !meta.is_file() { return; }
                            let Ok(hash) = hash_file(&path) else { return };
                            let _ = tx.send(PreparedFile {
                                hash,
                                kind: FileKind::ChatMedia,
                                label,
                                ext,
                                source: PreparedSource::Path(path),
                                len: meta.len(),
                                targets: vec![src],
                                announce: true,
                            });
                        })
                        .ok();
                }
            }
            Packet::MusicControl {
                seq,
                action,
                video_id,
                title,
                position_ms,
                duration_ms,
                sent_at_ms,
            } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                }
                let sender_name = self.peer_name(src);
                let _ = self.music_rx_tx.send(ReceivedMusicEvent {
                    addr: src,
                    sender_name,
                    seq,
                    action,
                    video_id,
                    title,
                    position_ms,
                    duration_ms,
                    sent_at_ms,
                });
            }
            Packet::InventoryItem {
                hash,
                kind,
                total_bytes,
                ext,
                name,
            } => {
                if let Some(rec) = self.peers.get_mut(&src) {
                    rec.connected = true;
                    rec.last_seen = Some(now);
                }
                self.handle_inventory_item(src, hash, kind, total_bytes, ext, name, now);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_screen_fragment(
        &mut self,
        src: SocketAddr,
        frame_id: u32,
        chunk_idx: u16,
        total_chunks: u16,
        keyframe: bool,
        width: u16,
        height: u16,
        data: Vec<u8>,
    ) {
        if total_chunks == 0 || total_chunks > 4000 || chunk_idx >= total_chunks || data.len() > 1200 {
            return;
        }
        // A newer frame supersedes any incomplete older one from this peer.
        self.partial_frames
            .retain(|(addr, id), _| *addr != src || *id >= frame_id);
        let key = (src, frame_id);
        let entry = self.partial_frames.entry(key).or_insert_with(|| PartialScreenFrame {
            chunks: vec![None; total_chunks as usize],
            received: 0,
            total: total_chunks,
            width,
            height,
            keyframe,
            started: Instant::now(),
        });
        if entry.total != total_chunks {
            return;
        }
        if entry.chunks[chunk_idx as usize].is_none() {
            entry.chunks[chunk_idx as usize] = Some(data);
            entry.received += 1;
        }
        if entry.received >= entry.total as usize {
            let done = self.partial_frames.remove(&key).expect("just inserted");
            let mut au = Vec::new();
            for chunk in done.chunks.into_iter().flatten() {
                au.extend_from_slice(&chunk);
            }
            let sender_name = self.peer_name(src);
            let _ = self.screen_rx_tx.try_send(ReceivedScreenFrame {
                addr: src,
                sender_name,
                au,
                width: done.width,
                height: done.height,
                keyframe: done.keyframe,
            });
        }
        self.partial_frames
            .retain(|_, p| p.started.elapsed() < Duration::from_secs(3));
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_announce(
        &mut self,
        src: SocketAddr,
        hash: [u8; 32],
        kind: FileKind,
        total_bytes: u64,
        total_chunks: u32,
        ext: String,
        label: String,
        now: Instant,
    ) {
        if total_chunks == 0 {
            return;
        }
        if kind == FileKind::Sticker && total_bytes > MAX_STICKER_BYTES {
            return;
        }

        let already_have = match kind {
            FileKind::Sticker | FileKind::Sound => self.media.has_hash(&hash),
            FileKind::ChatMedia => false,
        };

        if already_have {
            let ack = Packet::FileHave {
                hash,
                need_data: false,
            }
            .encode();
            let _ = self.socket.send_to(&ack, src);
            if kind == FileKind::Sticker {
                if let Some(sticker) = self.media.get_by_hash(&hash, &label) {
                    let _ = self.sticker_rx_tx.send(ReceivedStickerEvent {
                        sender_name: self.peer_name(src),
                        sticker,
                    });
                }
            }
            return;
        }

        if self.begin_inbound(
            src,
            hash,
            kind,
            total_bytes,
            total_chunks,
            ext,
            label,
            true,
            now,
        ) {
            let req = Packet::FileHave {
                hash,
                need_data: true,
            }
            .encode();
            let _ = self.socket.send_to(&req, src);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_inbound(
        &mut self,
        src: SocketAddr,
        hash: [u8; 32],
        kind: FileKind,
        total_bytes: u64,
        total_chunks: u32,
        ext: String,
        label: String,
        from_announce: bool,
        now: Instant,
    ) -> bool {
        if total_chunks == 0 {
            return false;
        }
        if kind == FileKind::Sticker && total_bytes > MAX_STICKER_BYTES {
            return false;
        }
        let key = (hash, src);
        if self.inbound_files.contains_key(&key) {
            return true;
        }
        let temp_path = self.media.incoming_transfer_path(&hash, src.port());
        let Ok(file) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp_path)
        else {
            return false;
        };
        if file.set_len(total_bytes).is_err() {
            let _ = std::fs::remove_file(&temp_path);
            return false;
        }
        self.inbound_files.insert(
            key,
            InboundFileJob {
                sender_addr: src,
                hash,
                kind,
                total_bytes,
                total_chunks,
                ext,
                label,
                file,
                temp_path,
                received: vec![false; total_chunks as usize],
                received_count: 0,
                created_at: now,
                from_announce,
            },
        );
        true
    }

    fn clear_inbound(&mut self) {
        for (_, job) in self.inbound_files.drain() {
            let _ = std::fs::remove_file(&job.temp_path);
        }
    }

    fn handle_have(&mut self, src: SocketAddr, hash: [u8; 32], need_data: bool) {
        if need_data {
            if let Some(job) = self.outbound_files.get_mut(&hash) {
                let total = job.total_chunks;
                job.pending_by_peer.entry(src).or_default().extend(0..total);
                return;
            }
            if self.loading_hashes.contains(&hash) {
                return;
            }
            if let Some(item) = self.media.entry_for_hash(&hash) {
                self.loading_hashes.insert(hash);
                let _ = self.prepared_tx.send(PreparedFile {
                    hash,
                    kind: item.kind,
                    label: item.name,
                    ext: item.ext,
                    source: PreparedSource::Path(item.path),
                    len: item.size,
                    targets: vec![src],
                    announce: false,
                });
            }
        } else if let Some(job) = self.outbound_files.get_mut(&hash) {
            job.pending_by_peer.remove(&src);
        }
    }

    fn handle_chunk(
        &mut self,
        src: SocketAddr,
        hash: [u8; 32],
        chunk_idx: u32,
        data: Vec<u8>,
        _now: Instant,
    ) {
        let mut ack_ok = true;
        let mut completed = false;
        if let Some(job) = self.inbound_files.get_mut(&(hash, src)) {
            let offset = chunk_idx as u64 * FILE_CHUNK_SIZE as u64;
            match job.received.get_mut(chunk_idx as usize) {
                Some(seen) if offset < job.total_bytes => {
                    if !*seen {
                        if write_all_at(&job.file, &data, offset).is_ok() {
                            *seen = true;
                            job.received_count += 1;
                        } else {
                            ack_ok = false;
                        }
                    }
                }
                _ => ack_ok = false,
            }
            if job.received_count >= job.total_chunks {
                completed = true;
            }
        }
        if ack_ok {
            let ack = Packet::FileChunkAck { hash, chunk_idx }.encode();
            let _ = self.socket.send_to(&ack, src);
        }
        if completed {
            if let Some(job) = self.inbound_files.remove(&(hash, src)) {
                self.finish_inbound(job);
            }
        }
    }

    fn finish_inbound(&mut self, job: InboundFileJob) {
        let temp_path = job.temp_path.clone();
        let valid = job.file.metadata().map(|m| m.len()).unwrap_or(0) == job.total_bytes
            && hash_file(&temp_path)
                .map(|hash| hash == job.hash)
                .unwrap_or(false);
        if !valid {
            let _ = std::fs::remove_file(&temp_path);
            return;
        }

        let sender_name = self.peer_name(job.sender_addr);
        match job.kind {
            FileKind::Sticker => {
                if job.total_bytes > MAX_STICKER_BYTES {
                    let _ = std::fs::remove_file(&temp_path);
                    return;
                }
                let bytes = match std::fs::read(&temp_path) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        let _ = std::fs::remove_file(&temp_path);
                        return;
                    }
                };
                match self.media.store_received_sticker(
                    job.hash,
                    &job.ext,
                    &job.label,
                    bytes.clone(),
                ) {
                    Ok(sticker) => {
                        // Keep it in the sticker library too so auto-sync can
                        // share it back to other squad members later.
                        let safe_ext = sticker.ext.clone();
                        let _ = self
                            .media
                            .store_received_sticker_file(&job.label, &safe_ext, &bytes);
                        let _ = std::fs::remove_file(&temp_path);
                        let _ = self.media_rx_tx.send(ReceivedMediaEvent {
                            sender_name: sender_name.clone(),
                            kind: FileKind::Sticker,
                            name: job.label.clone(),
                            ext: safe_ext.clone(),
                            path: self.media.cache_path_for(&job.hash, &safe_ext),
                            size: sticker.wire_bytes.len() as u64,
                            hash: job.hash,
                        });
                        if job.from_announce {
                            let _ = self.sticker_rx_tx.send(ReceivedStickerEvent {
                                sender_name,
                                sticker,
                            });
                        }
                    }
                    Err(_) => {
                        let _ = std::fs::remove_file(&temp_path);
                    }
                }
            }
            FileKind::Sound | FileKind::ChatMedia => {
                match self
                    .media
                    .adopt_received_file(job.kind, &job.label, &job.ext, &temp_path)
                {
                    Ok(path) => {
                        let _ = self.media_rx_tx.send(ReceivedMediaEvent {
                            sender_name,
                            kind: job.kind,
                            name: job.label,
                            ext: job.ext,
                            path,
                            size: job.total_bytes,
                            hash: job.hash,
                        });
                    }
                    Err(_) => {
                        let _ = std::fs::remove_file(&temp_path);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_inventory_item(
        &mut self,
        src: SocketAddr,
        hash: [u8; 32],
        kind: FileKind,
        total_bytes: u64,
        ext: String,
        name: String,
        now: Instant,
    ) {
        if !self.auto_sync.enabled_for(kind) {
            return;
        }
        if kind == FileKind::Sticker && total_bytes > MAX_STICKER_BYTES {
            return;
        }
        let total_chunks = total_bytes.div_ceil(FILE_CHUNK_SIZE as u64) as u32;
        if total_chunks == 0 {
            return;
        }
        if self.media.has_hash(&hash) || self.inbound_files.contains_key(&(hash, src)) {
            return;
        }
        if !self.begin_inbound(
            src,
            hash,
            kind,
            total_bytes,
            total_chunks,
            ext,
            name,
            false,
            now,
        ) {
            return;
        }
        let req = Packet::FileHave {
            hash,
            need_data: true,
        }
        .encode();
        let _ = self.socket.send_to(&req, src);
    }

    fn maybe_send_inventory(&mut self, addr: SocketAddr) {
        let should = {
            let Some(rec) = self.peers.get(&addr) else {
                return;
            };
            rec.connected && !rec.inventory_sent
        };
        if should {
            self.send_inventory(addr);
            if let Some(rec) = self.peers.get_mut(&addr) {
                rec.inventory_sent = true;
            }
        }
    }

    fn send_inventory(&self, addr: SocketAddr) {
        for item in self.media.inventory() {
            if !self.auto_sync.enabled_for(item.kind) {
                continue;
            }
            let pkt = Packet::InventoryItem {
                hash: item.hash,
                kind: item.kind,
                total_bytes: item.size,
                ext: item.ext,
                name: item.name,
            }
            .encode();
            let _ = self.socket.send_to(&pkt, addr);
        }
    }

    fn tick_transfers(&mut self, now: Instant) {
        // Drop jobs that are finished or too old. Large transfers stay alive for
        // several minutes so slow links can finish.
        self.outbound_files.retain(|_, job| {
            let age = now.duration_since(job.created_at);
            if !job.pending_by_peer.is_empty() {
                age < Duration::from_secs(600)
            } else if job.announce {
                // Keep announced files long enough for a peer that just
                // reconnected to request them.
                age < Duration::from_secs(120)
            } else {
                age < Duration::from_secs(60)
            }
        });
        let expired: Vec<([u8; 32], SocketAddr)> = self
            .inbound_files
            .iter()
            .filter(|(_, job)| now.duration_since(job.created_at) >= Duration::from_secs(600))
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            if let Some(job) = self.inbound_files.remove(&key) {
                let _ = std::fs::remove_file(&job.temp_path);
            }
        }

        // Re-announce recently sent files so a lost datagram or a peer that
        // just finished connecting still learns about the transfer.
        let reannounce: Vec<([u8; 32], FileKind, u64, u32, String, String)> = self
            .outbound_files
            .values()
            .filter(|job| {
                job.announce
                    && now.duration_since(job.created_at) < Duration::from_secs(30)
                    && now.duration_since(job.last_announce) >= Duration::from_millis(900)
            })
            .map(|job| {
                (
                    job.hash,
                    job.kind,
                    job.source.len(),
                    job.total_chunks,
                    job.ext.clone(),
                    job.label.clone(),
                )
            })
            .collect();
        for (hash, kind, len, chunks, ext, label) in reannounce {
            self.announce_file(hash, kind, len, chunks, &ext, &label);
        }

        const BURST: usize = 192;
        let len = |job: &OutboundFileJob| job.source.len();
        for job in self.outbound_files.values_mut() {
            if now.duration_since(job.last_tx) < Duration::from_millis(6) {
                continue;
            }
            job.last_tx = now;
            let total_len = len(job);
            for (&peer_addr, missing) in job.pending_by_peer.iter() {
                for &chunk_idx in missing.iter().take(BURST) {
                    let start = chunk_idx as u64 * FILE_CHUNK_SIZE as u64;
                    if start < total_len {
                        if let Some(data) = job.source.read_chunk(chunk_idx) {
                            let pkt = Packet::FileChunk {
                                hash: job.hash,
                                chunk_idx,
                                total_chunks: job.total_chunks,
                                data,
                            }
                            .encode();
                            let _ = self.socket.send_to(&pkt, peer_addr);
                        }
                    }
                }
            }
        }
    }

    fn tick_chats(&mut self, now: Instant) {
        self.outbound_chats.retain(|_, job| {
            !job.pending_peers.is_empty()
                && job.retries < 8
                && now.duration_since(job.created_at) < Duration::from_secs(8)
        });
        for job in self.outbound_chats.values_mut() {
            if now.duration_since(job.last_tx) >= Duration::from_millis(180) {
                job.last_tx = now;
                job.retries += 1;
                let pkt = Packet::Chat {
                    msg_id: job.msg_id,
                    text: job.text.clone(),
                }
                .encode();
                for &addr in &job.pending_peers {
                    let _ = self.socket.send_to(&pkt, addr);
                }
            }
        }
        self.seen_chats
            .retain(|_, t| now.duration_since(*t) < Duration::from_secs(30));
    }

    fn tick_peers(&mut self, now: Instant, last_gossip: &mut Instant) {
        if now.duration_since(*last_gossip) < Duration::from_millis(1500) {
            return;
        }
        *last_gossip = now;
        let hello = Packet::Hello {
            name: self.display_name.clone(),
        }
        .encode();

        let active_list: Vec<PeerGossipEntry> = self
            .peers
            .values()
            .filter(|p| p.connected)
            .map(|p| PeerGossipEntry {
                addr: p.addr,
                name: p.name.clone(),
            })
            .collect();

        let mut newly_connected: Vec<SocketAddr> = Vec::new();
        let mut ping_targets: Vec<SocketAddr> = Vec::new();
        for p in self.peers.values_mut() {
            if let Some(seen) = p.last_seen {
                if now.duration_since(seen) > Duration::from_secs(12) && p.connected {
                    p.connected = false;
                    p.inventory_sent = false;
                }
            }
            if let Some((_, sent_at)) = p.pending_ping {
                if now.duration_since(sent_at) > Duration::from_secs(3) {
                    p.pending_ping = None;
                    p.rtt_ms = None;
                }
            }
            let due = p
                .last_ping_at
                .map(|t| now.duration_since(t) >= Duration::from_secs(1))
                .unwrap_or(true);
            if p.connected && p.pending_ping.is_none() && due {
                ping_targets.push(p.addr);
            }
            if p.connected
                || p.manual
                || now.duration_since(p.last_hello_sent) < Duration::from_secs(20)
            {
                let _ = self.socket.send_to(&hello, p.addr);
                p.last_hello_sent = now;
            }
            if p.connected && !p.inventory_sent {
                newly_connected.push(p.addr);
            }
            if p.connected && active_list.len() > 1 {
                let filtered: Vec<PeerGossipEntry> = active_list
                    .iter()
                    .filter(|e| e.addr != p.addr)
                    .cloned()
                    .collect();
                if !filtered.is_empty() {
                    let gossip = Packet::PeerList { peers: filtered }.encode();
                    let _ = self.socket.send_to(&gossip, p.addr);
                }
            }
        }
        for addr in newly_connected {
            self.send_inventory(addr);
            self.send_hosted_advert(addr);
            if let Some(rec) = self.peers.get_mut(&addr) {
                rec.inventory_sent = true;
            }
        }
        for addr in ping_targets {
            self.send_ping(addr);
        }
    }

    fn publish_snapshot(&mut self, now: Instant, last_snapshot: &mut Instant) {
        if now.duration_since(*last_snapshot) < Duration::from_millis(200) {
            return;
        }
        *last_snapshot = now;
        let mut list: Vec<PeerInfo> = self
            .peers
            .values()
            .map(|p| PeerInfo {
                addr: p.addr,
                name: p.name.clone(),
                connected: p.connected,
                rtt_ms: p.rtt_ms,
                last_seen_ms: p
                    .last_seen
                    .map(|seen| now.duration_since(seen).as_millis().min(u64::MAX as u128) as u64),
                screen_sharing: p.screen_sharing,
                screen_video: p.screen_video,
                screen_width: p.screen_width,
                screen_height: p.screen_height,
                hosted: if p.connected {
                    self.peer_hosted.get(&p.addr).cloned().unwrap_or_default()
                } else {
                    Vec::new()
                },
            })
            .collect();
        list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        *self.peers_snapshot.lock().unwrap() = list;
    }

    fn peer_name(&self, addr: SocketAddr) -> String {
        self.peers
            .get(&addr)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| addr.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{AudioSettings, AudioShared};
    use crate::media::DecodedFrame;
    use image::{DynamicImage, ImageBuffer, Rgba};
    use std::io::Cursor;

    #[test]
    fn inventory_autosync_transfers_missing_sound() {
        let base = std::env::temp_dir().join(format!("tailvoice_sync_test_{}", std::process::id()));
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        let _ = std::fs::create_dir_all(&dir_a);
        let _ = std::fs::create_dir_all(&dir_b);
        // Any bytes are enough: auto-sync only hashes and copies the file.
        std::fs::write(dir_a.join("beep.wav"), b"fake wav payload").unwrap();

        let audio_a = AudioShared::new(AudioSettings::default());
        let audio_b = AudioShared::new(AudioSettings::default());
        let media_a = Arc::new(MediaLibrary::new(
            dir_a.clone(),
            dir_a.clone(),
            dir_a.clone(),
            dir_a.clone(),
        ));
        let media_b = Arc::new(MediaLibrary::new(
            dir_b.clone(),
            dir_b.clone(),
            dir_b.clone(),
            dir_b.clone(),
        ));

        let (_tx_a, rx_a) = crossbeam_channel::unbounded();
        let (_tx_b, rx_b) = crossbeam_channel::unbounded();
        let (st_tx_a, _st_rx_a) = crossbeam_channel::unbounded();
        let (st_tx_b, _st_rx_b) = crossbeam_channel::unbounded();
        let (ch_tx_a, _ch_rx_a) = crossbeam_channel::unbounded();
        let (ch_tx_b, _ch_rx_b) = crossbeam_channel::unbounded();
        let (md_tx_a, _md_rx_a) = crossbeam_channel::unbounded();
        let (_sc_tx_a, _sc_rx_a) = crossbeam_channel::unbounded();
        let (_mu_tx_a, _mu_rx_a) = crossbeam_channel::unbounded();
        let (md_tx_b, md_rx_b) = crossbeam_channel::unbounded();
        let (_sc_tx_b, _sc_rx_b) = crossbeam_channel::unbounded();
        let (_mu_tx_b, _mu_rx_b) = crossbeam_channel::unbounded();

        let net_a = start_network(
            0,
            "Alice".into(),
            vec![],
            audio_a,
            media_a,
            rx_a,
            st_tx_a,
            ch_tx_a,
            md_tx_a,
            _sc_tx_a,
            _mu_tx_a,
            AutoSync::new(true, true),
        );
        let net_b = start_network(
            0,
            "Bob".into(),
            vec![],
            audio_b,
            Arc::clone(&media_b),
            rx_b,
            st_tx_b,
            ch_tx_b,
            md_tx_b,
            _sc_tx_b,
            _mu_tx_b,
            AutoSync::new(true, true),
        );

        net_a
            .cmd_tx
            .send(NetCommand::ConnectPeer {
                addr_str: format!("127.0.0.1:{}", net_b.bound_port),
                manual: true,
            })
            .unwrap();

        let event = md_rx_b
            .recv_timeout(Duration::from_secs(5))
            .expect("peer B should auto-sync the sound");
        assert_eq!(event.sender_name, "Alice");
        assert_eq!(event.kind, FileKind::Sound);
        assert_eq!(event.name, "beep");
        assert_eq!(event.ext, "wav");
        assert_eq!(std::fs::read(&event.path).unwrap(), b"fake wav payload");
        assert!(media_b.has_hash(&event.hash));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn p2p_handshake_and_file_transfer() {
        let base = std::env::temp_dir().join(format!("tailvoice_net_test_{}", std::process::id()));
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        let _ = std::fs::create_dir_all(&dir_a);
        let _ = std::fs::create_dir_all(&dir_b);

        let audio_a = AudioShared::new(AudioSettings::default());
        let audio_b = AudioShared::new(AudioSettings::default());
        let media_a = Arc::new(MediaLibrary::new(
            dir_a.clone(),
            dir_a.clone(),
            dir_a.clone(),
            dir_a.clone(),
        ));
        let media_b = Arc::new(MediaLibrary::new(
            dir_b.clone(),
            dir_b.clone(),
            dir_b.clone(),
            dir_b.clone(),
        ));

        let (_tx_a, rx_a) = crossbeam_channel::unbounded();
        let (_tx_b, rx_b) = crossbeam_channel::unbounded();
        let (st_tx_a, _st_rx_a) = crossbeam_channel::unbounded();
        let (st_tx_b, st_rx_b) = crossbeam_channel::unbounded();
        let (ch_tx_a, _ch_rx_a) = crossbeam_channel::unbounded();
        let (ch_tx_b, ch_rx_b) = crossbeam_channel::unbounded();
        let (md_tx_a, _md_rx_a) = crossbeam_channel::unbounded();
        let (_sc_tx_a, _sc_rx_a) = crossbeam_channel::unbounded();
        let (_mu_tx_a, _mu_rx_a) = crossbeam_channel::unbounded();
        let (md_tx_b, _md_rx_b) = crossbeam_channel::unbounded();
        let (_sc_tx_b, _sc_rx_b) = crossbeam_channel::unbounded();
        let (_mu_tx_b, _mu_rx_b) = crossbeam_channel::unbounded();
        let sync_a = AutoSync::new(true, true);
        let sync_b = AutoSync::new(true, true);

        let net_a = start_network(
            0,
            "Alice".into(),
            vec![],
            audio_a,
            media_a,
            rx_a,
            st_tx_a,
            ch_tx_a,
            md_tx_a,
            _sc_tx_a,
            _mu_tx_a,
            sync_a,
        );
        let net_b = start_network(
            0,
            "Bob".into(),
            vec![],
            audio_b,
            media_b,
            rx_b,
            st_tx_b,
            ch_tx_b,
            md_tx_b,
            _sc_tx_b,
            _mu_tx_b,
            sync_b,
        );
        assert!(net_a.bind_error.is_none());
        assert!(net_b.bind_error.is_none());

        net_a
            .cmd_tx
            .send(NetCommand::ConnectPeer {
                addr_str: format!("127.0.0.1:{}", net_b.bound_port),
                manual: true,
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let connected = net_a
                .peers_snapshot
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.connected);
            if connected {
                break;
            }
            assert!(Instant::now() < deadline, "peers failed to connect");
            thread::sleep(Duration::from_millis(20));
        }

        // Generate a noisy >3KB PNG so it spans multiple UDP chunks
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(128, 128, |x, y| {
            Rgba([
                ((x * 37 + y * 13) % 255) as u8,
                ((x * 73 ^ y * 29) % 255) as u8,
                ((x * 11 + y * 97) % 255) as u8,
                255,
            ])
        });
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        assert!(png_bytes.len() > FILE_CHUNK_SIZE * 2);
        let hash = *blake3::hash(&png_bytes).as_bytes();

        let sticker = DecodedSticker {
            hash,
            label: "hype".into(),
            ext: "png".into(),
            frames: Arc::new(vec![DecodedFrame {
                width: 128,
                height: 128,
                rgba: vec![0; 128 * 128 * 4],
                delay_ms: 1000,
            }]),
            wire_bytes: Arc::new(png_bytes.clone()),
        };
        net_a
            .cmd_tx
            .send(NetCommand::ShareFile {
                kind: FileKind::Sticker,
                name: "hype".into(),
                ext: "png".into(),
                bytes: png_bytes.clone(),
            })
            .unwrap();
        let _ = sticker; // keep the type import exercised

        let recv_ev = st_rx_b
            .recv_timeout(Duration::from_secs(5))
            .expect("peer B should receive sticker");
        assert_eq!(recv_ev.sender_name, "Alice");
        assert_eq!(recv_ev.sticker.hash, hash);
        assert_eq!(recv_ev.sticker.label, "hype");

        net_a
            .cmd_tx
            .send(NetCommand::SendChat("gg ez".into()))
            .unwrap();
        let chat_ev = ch_rx_b
            .recv_timeout(Duration::from_secs(2))
            .expect("peer B should receive chat");
        assert_eq!(chat_ev.sender_name, "Alice");
        assert_eq!(chat_ev.text, "gg ez");

        let _ = std::fs::remove_dir_all(&base);
    }
}
