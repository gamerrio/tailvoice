use crate::audio::{AudioShared, OutboundAudio};
use crate::config::DEFAULT_PORT;
use crate::media::{DecodedSticker, MediaLibrary};
use crate::protocol::{Packet, PeerGossipEntry, STICKER_CHUNK_SIZE};
use crossbeam_channel::{Receiver, Sender};
use std::collections::{HashMap, HashSet};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct PeerInfo {
    pub addr: SocketAddr,
    pub name: String,
    pub connected: bool,
}

#[derive(Clone, Debug)]
pub enum NetCommand {
    ConnectPeer { addr_str: String, manual: bool },
    SwitchGroupPeers(Vec<String>),
    DisconnectAll,
    RemovePeer { addr: SocketAddr },
    SetDisplayName(String),
    BroadcastSticker(DecodedSticker),
    SendChat(String),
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
}

struct OutboundStickerJob {
    sticker: DecodedSticker,
    total_chunks: u16,
    created_at: Instant,
    /// Per peer: set of unacked chunk indices (None until peer requests need_data=true).
    pending_by_peer: HashMap<SocketAddr, HashSet<u16>>,
    last_tx: Instant,
    retries: u8,
}

struct InboundStickerJob {
    sender_addr: SocketAddr,
    total_bytes: u32,
    total_chunks: u16,
    ext: String,
    label: String,
    chunks: Vec<Option<Vec<u8>>>,
    received_count: u16,
    created_at: Instant,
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

pub fn start_network(
    listen_port: u16,
    initial_name: String,
    initial_peers: Vec<String>,
    audio: Arc<AudioShared>,
    media: Arc<MediaLibrary>,
    audio_out_rx: Receiver<OutboundAudio>,
    sticker_rx_tx: Sender<ReceivedStickerEvent>,
    chat_rx_tx: Sender<ReceivedChatEvent>,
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

    let snapshot_clone = Arc::clone(&peers_snapshot);
    thread::Builder::new()
        .name("p2p-mesh".into())
        .spawn(move || {
            run_mesh_loop(
                socket,
                initial_name,
                initial_peers,
                audio,
                media,
                audio_out_rx,
                cmd_rx,
                sticker_rx_tx,
                chat_rx_tx,
                snapshot_clone,
            );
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

#[allow(clippy::too_many_arguments)]
fn run_mesh_loop(
    socket: UdpSocket,
    mut display_name: String,
    initial_peers: Vec<String>,
    audio: Arc<AudioShared>,
    media: Arc<MediaLibrary>,
    audio_out_rx: Receiver<OutboundAudio>,
    cmd_rx: Receiver<NetCommand>,
    sticker_rx_tx: Sender<ReceivedStickerEvent>,
    chat_rx_tx: Sender<ReceivedChatEvent>,
    peers_snapshot: Arc<Mutex<Vec<PeerInfo>>>,
) {
    let mut peers: HashMap<SocketAddr, PeerRecord> = HashMap::new();
    let mut outbound_stickers: HashMap<[u8; 32], OutboundStickerJob> = HashMap::new();
    let mut inbound_stickers: HashMap<([u8; 32], SocketAddr), InboundStickerJob> = HashMap::new();
    let mut recently_shown: HashMap<([u8; 32], SocketAddr), Instant> = HashMap::new();
    let mut outbound_chats: HashMap<u64, OutboundChatJob> = HashMap::new();
    let mut seen_chats: HashMap<(SocketAddr, u64), Instant> = HashMap::new();
    let mut next_chat_id: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);

    for p in initial_peers {
        if let Ok(addr) = resolve_peer_addr(&p) {
            peers.insert(
                addr,
                PeerRecord {
                    addr,
                    name: p,
                    connected: false,
                    manual: true,
                    last_seen: None,
                    last_hello_sent: Instant::now() - Duration::from_secs(10),
                },
            );
        }
    }

    let mut recv_buf = [0u8; 2048];
    let mut last_gossip = Instant::now();
    let mut last_snapshot = Instant::now();

    loop {
        let mut did_work = false;

        // 1. Drain commands from UI / IPC
        while let Ok(cmd) = cmd_rx.try_recv() {
            did_work = true;
            match cmd {
                NetCommand::ConnectPeer { addr_str, manual } => {
                    if let Ok(addr) = resolve_peer_addr(&addr_str) {
                        let rec = peers.entry(addr).or_insert_with(|| PeerRecord {
                            addr,
                            name: addr_str.clone(),
                            connected: false,
                            manual,
                            last_seen: None,
                            last_hello_sent: Instant::now() - Duration::from_secs(10),
                        });
                        if manual {
                            rec.manual = true;
                        }
                        let pkt = Packet::Hello {
                            name: display_name.clone(),
                        }
                        .encode();
                        let _ = socket.send_to(&pkt, addr);
                        rec.last_hello_sent = Instant::now();
                    }
                }
                NetCommand::SwitchGroupPeers(addrs) => {
                    peers.clear();
                    let hello = Packet::Hello {
                        name: display_name.clone(),
                    }
                    .encode();
                    for addr_str in addrs {
                        if let Ok(addr) = resolve_peer_addr(&addr_str) {
                            let _ = socket.send_to(&hello, addr);
                            peers.insert(
                                addr,
                                PeerRecord {
                                    addr,
                                    name: addr_str,
                                    connected: false,
                                    manual: true,
                                    last_seen: None,
                                    last_hello_sent: Instant::now(),
                                },
                            );
                        }
                    }
                }
                NetCommand::DisconnectAll => {
                    peers.clear();
                }
                NetCommand::RemovePeer { addr } => {
                    peers.remove(&addr);
                }
                NetCommand::SetDisplayName(name) => {
                    display_name = name;
                    let pkt = Packet::Hello {
                        name: display_name.clone(),
                    }
                    .encode();
                    for addr in peers.keys() {
                        let _ = socket.send_to(&pkt, addr);
                    }
                }
                NetCommand::BroadcastSticker(sticker) => {
                    let total_bytes = sticker.wire_bytes.len() as u32;
                    let total_chunks =
                        sticker.wire_bytes.len().div_ceil(STICKER_CHUNK_SIZE).max(1) as u16;
                    let announce = Packet::StickerAnnounce {
                        hash: sticker.hash,
                        total_bytes,
                        total_chunks,
                        ext: sticker.ext.clone(),
                        label: sticker.label.clone(),
                    }
                    .encode();
                    for p in peers.values() {
                        if p.connected {
                            let _ = socket.send_to(&announce, p.addr);
                        }
                    }
                    outbound_stickers.insert(
                        sticker.hash,
                        OutboundStickerJob {
                            sticker,
                            total_chunks,
                            created_at: Instant::now(),
                            pending_by_peer: HashMap::new(),
                            last_tx: Instant::now(),
                            retries: 0,
                        },
                    );
                }
                NetCommand::SendChat(text) => {
                    let msg_id = next_chat_id;
                    next_chat_id = next_chat_id.wrapping_add(1);
                    let pkt = Packet::Chat {
                        msg_id,
                        text: text.clone(),
                    }
                    .encode();
                    let mut pending_peers = HashSet::new();
                    for p in peers.values() {
                        if p.connected {
                            let _ = socket.send_to(&pkt, p.addr);
                            pending_peers.insert(p.addr);
                        }
                    }
                    if !pending_peers.is_empty() {
                        outbound_chats.insert(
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
            }
        }

        // 2. Drain outbound audio frames (voice + soundboard) -> send to all connected peers
        while let Ok(out_audio) = audio_out_rx.try_recv() {
            did_work = true;
            if peers.values().any(|p| p.connected) {
                let bytes = Packet::Audio {
                    kind: out_audio.kind,
                    seq: out_audio.seq,
                    adpcm: out_audio.adpcm,
                }
                .encode();
                for p in peers.values() {
                    if p.connected {
                        let _ = socket.send_to(&bytes, p.addr);
                    }
                }
            }
        }

        // 3. Receive incoming UDP packets
        loop {
            match socket.recv_from(&mut recv_buf) {
                Ok((len, src)) => {
                    did_work = true;
                    if let Some(pkt) = Packet::decode(&recv_buf[..len]) {
                        handle_packet(
                            &socket,
                            src,
                            pkt,
                            &display_name,
                            &mut peers,
                            &audio,
                            &media,
                            &mut outbound_stickers,
                            &mut inbound_stickers,
                            &mut recently_shown,
                            &mut outbound_chats,
                            &mut seen_chats,
                            &sticker_rx_tx,
                            &chat_rx_tx,
                        );
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        let now = Instant::now();

        // 4. Retransmit pending sticker chunks every 120ms
        outbound_stickers.retain(|_, job| now.duration_since(job.created_at) < Duration::from_secs(15));
        for job in outbound_stickers.values_mut() {
            if !job.pending_by_peer.is_empty()
                && now.duration_since(job.last_tx) >= Duration::from_millis(120)
                && job.retries < 12
            {
                job.last_tx = now;
                job.retries += 1;
                for (&peer_addr, missing) in &job.pending_by_peer {
                    // Send up to 16 chunks per burst to avoid flooding voice
                    for &chunk_idx in missing.iter().take(16) {
                        let start = (chunk_idx as usize) * STICKER_CHUNK_SIZE;
                        let end = (start + STICKER_CHUNK_SIZE).min(job.sticker.wire_bytes.len());
                        if start < end {
                            let pkt = Packet::StickerChunk {
                                hash: job.sticker.hash,
                                chunk_idx,
                                total_chunks: job.total_chunks,
                                data: job.sticker.wire_bytes[start..end].to_vec(),
                            }
                            .encode();
                            let _ = socket.send_to(&pkt, peer_addr);
                        }
                    }
                }
            }
        }

        inbound_stickers
            .retain(|_, job| now.duration_since(job.created_at) < Duration::from_secs(15));
        recently_shown.retain(|_, t| now.duration_since(*t) < Duration::from_secs(2));

        // Retransmit unacked chat messages every 150ms
        outbound_chats.retain(|_, job| {
            !job.pending_peers.is_empty()
                && job.retries < 6
                && now.duration_since(job.created_at) < Duration::from_secs(6)
        });
        for job in outbound_chats.values_mut() {
            if now.duration_since(job.last_tx) >= Duration::from_millis(150) {
                job.last_tx = now;
                job.retries += 1;
                let pkt = Packet::Chat {
                    msg_id: job.msg_id,
                    text: job.text.clone(),
                }
                .encode();
                for &addr in &job.pending_peers {
                    let _ = socket.send_to(&pkt, addr);
                }
            }
        }
        seen_chats.retain(|_, t| now.duration_since(*t) < Duration::from_secs(30));

        // 5. Periodic keepalive + peer mesh gossip every 1.5s
        if now.duration_since(last_gossip) >= Duration::from_millis(1500) {
            last_gossip = now;
            let hello = Packet::Hello {
                name: display_name.clone(),
            }
            .encode();

            let active_list: Vec<PeerGossipEntry> = peers
                .values()
                .filter(|p| p.connected)
                .map(|p| PeerGossipEntry {
                    addr: p.addr,
                    name: p.name.clone(),
                })
                .collect();

            for p in peers.values_mut() {
                if let Some(seen) = p.last_seen {
                    if now.duration_since(seen) > Duration::from_secs(12) {
                        p.connected = false;
                    }
                }
                if p.connected || p.manual || now.duration_since(p.last_hello_sent) < Duration::from_secs(20) {
                    let _ = socket.send_to(&hello, p.addr);
                    p.last_hello_sent = now;
                }
                if p.connected && active_list.len() > 1 {
                    let filtered: Vec<PeerGossipEntry> = active_list
                        .iter()
                        .filter(|e| e.addr != p.addr)
                        .cloned()
                        .collect();
                    if !filtered.is_empty() {
                        let gossip = Packet::PeerList { peers: filtered }.encode();
                        let _ = socket.send_to(&gossip, p.addr);
                    }
                }
            }
        }

        // 6. Publish snapshot to UI every 200ms
        if now.duration_since(last_snapshot) >= Duration::from_millis(200) {
            last_snapshot = now;
            let mut list: Vec<PeerInfo> = peers
                .values()
                .map(|p| PeerInfo {
                    addr: p.addr,
                    name: p.name.clone(),
                    connected: p.connected,
                })
                .collect();
            list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            *peers_snapshot.lock().unwrap() = list;
        }

        if !did_work {
            thread::sleep(Duration::from_millis(4));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_packet(
    socket: &UdpSocket,
    src: SocketAddr,
    pkt: Packet,
    display_name: &str,
    peers: &mut HashMap<SocketAddr, PeerRecord>,
    audio: &AudioShared,
    media: &MediaLibrary,
    outbound_stickers: &mut HashMap<[u8; 32], OutboundStickerJob>,
    inbound_stickers: &mut HashMap<([u8; 32], SocketAddr), InboundStickerJob>,
    recently_shown: &mut HashMap<([u8; 32], SocketAddr), Instant>,
    outbound_chats: &mut HashMap<u64, OutboundChatJob>,
    seen_chats: &mut HashMap<(SocketAddr, u64), Instant>,
    sticker_rx_tx: &Sender<ReceivedStickerEvent>,
    chat_rx_tx: &Sender<ReceivedChatEvent>,
) {
    let now = Instant::now();

    match pkt {
        Packet::Hello { name } => {
            let rec = peers.entry(src).or_insert_with(|| PeerRecord {
                addr: src,
                name: name.clone(),
                connected: true,
                manual: false,
                last_seen: Some(now),
                last_hello_sent: now,
            });
            rec.name = if name.is_empty() {
                src.to_string()
            } else {
                name
            };
            rec.connected = true;
            rec.last_seen = Some(now);
            let ack = Packet::HelloAck {
                name: display_name.to_string(),
            }
            .encode();
            let _ = socket.send_to(&ack, src);
        }
        Packet::HelloAck { name } => {
            if let Some(rec) = peers.get_mut(&src) {
                if !name.is_empty() {
                    rec.name = name;
                }
                rec.connected = true;
                rec.last_seen = Some(now);
            }
        }
        Packet::PeerList { peers: gossiped } => {
            if let Some(rec) = peers.get_mut(&src) {
                rec.connected = true;
                rec.last_seen = Some(now);
            }
            let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(DEFAULT_PORT);
            for entry in gossiped {
                if entry.addr == src {
                    continue;
                }
                // Avoid adding ourselves if gossip echoed loopback
                if entry.addr.ip().is_loopback() && entry.addr.port() == local_port {
                    continue;
                }
                if !peers.contains_key(&entry.addr) {
                    peers.insert(
                        entry.addr,
                        PeerRecord {
                            addr: entry.addr,
                            name: entry.name,
                            connected: false,
                            manual: false,
                            last_seen: None,
                            last_hello_sent: now,
                        },
                    );
                    let hello = Packet::Hello {
                        name: display_name.to_string(),
                    }
                    .encode();
                    let _ = socket.send_to(&hello, entry.addr);
                }
            }
        }
        Packet::Audio { kind, seq: _, adpcm } => {
            if let Some(rec) = peers.get_mut(&src) {
                rec.connected = true;
                rec.last_seen = Some(now);
            }
            audio.push_remote_audio(src, kind, &adpcm);
        }
        Packet::StickerAnnounce {
            hash,
            total_bytes,
            total_chunks,
            ext,
            label,
        } => {
            let sender_name = peers
                .get(&src)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| src.to_string());

            if let Some(cached) = media.get_by_hash(&hash, &label) {
                let ack = Packet::StickerHave {
                    hash,
                    need_data: false,
                }
                .encode();
                let _ = socket.send_to(&ack, src);
                if !recently_shown.contains_key(&(hash, src)) {
                    recently_shown.insert((hash, src), now);
                    let _ = sticker_rx_tx.send(ReceivedStickerEvent {
                        sender_name,
                        sticker: cached,
                    });
                }
            } else if total_chunks > 0 && total_bytes > 0 && total_bytes <= 2 * 1024 * 1024 {
                inbound_stickers.entry((hash, src)).or_insert_with(|| InboundStickerJob {
                    sender_addr: src,
                    total_bytes,
                    total_chunks,
                    ext,
                    label,
                    chunks: vec![None; total_chunks as usize],
                    received_count: 0,
                    created_at: now,
                });
                let req = Packet::StickerHave {
                    hash,
                    need_data: true,
                }
                .encode();
                let _ = socket.send_to(&req, src);
            }
        }
        Packet::StickerHave { hash, need_data } => {
            if let Some(job) = outbound_stickers.get_mut(&hash) {
                if !need_data {
                    job.pending_by_peer.remove(&src);
                } else {
                    let missing: HashSet<u16> = (0..job.total_chunks).collect();
                    job.pending_by_peer.insert(src, missing);
                    // Send initial burst immediately
                    for chunk_idx in 0..job.total_chunks.min(24) {
                        let start = (chunk_idx as usize) * STICKER_CHUNK_SIZE;
                        let end = (start + STICKER_CHUNK_SIZE).min(job.sticker.wire_bytes.len());
                        if start < end {
                            let pkt = Packet::StickerChunk {
                                hash,
                                chunk_idx,
                                total_chunks: job.total_chunks,
                                data: job.sticker.wire_bytes[start..end].to_vec(),
                            }
                            .encode();
                            let _ = socket.send_to(&pkt, src);
                        }
                    }
                    job.last_tx = now;
                }
            }
        }
        Packet::StickerChunk {
            hash,
            chunk_idx,
            total_chunks: _,
            data,
        } => {
            let ack = Packet::StickerChunkAck { hash, chunk_idx }.encode();
            let _ = socket.send_to(&ack, src);

            let mut completed_bytes: Option<(String, String, Vec<u8>)> = None;
            if let Some(job) = inbound_stickers.get_mut(&(hash, src)) {
                if let Some(slot) = job.chunks.get_mut(chunk_idx as usize) {
                    if slot.is_none() {
                        *slot = Some(data);
                        job.received_count += 1;
                    }
                }
                if job.received_count >= job.total_chunks {
                    let mut full = Vec::with_capacity(job.total_bytes as usize);
                    for part in job.chunks.iter().flatten() {
                        full.extend_from_slice(part);
                    }
                    completed_bytes = Some((job.ext.clone(), job.label.clone(), full));
                }
            }
            if let Some((ext, label, full)) = completed_bytes {
                let sender_addr = inbound_stickers
                    .remove(&(hash, src))
                    .map(|j| j.sender_addr)
                    .unwrap_or(src);
                let sender_name = peers
                    .get(&sender_addr)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| sender_addr.to_string());
                if let Ok(decoded) = media.store_received_sticker(hash, &ext, &label, full) {
                    if !recently_shown.contains_key(&(hash, src)) {
                        recently_shown.insert((hash, src), now);
                        let _ = sticker_rx_tx.send(ReceivedStickerEvent {
                            sender_name,
                            sticker: decoded,
                        });
                    }
                }
            }
        }
        Packet::StickerChunkAck { hash, chunk_idx } => {
            if let Some(job) = outbound_stickers.get_mut(&hash) {
                if let Some(missing) = job.pending_by_peer.get_mut(&src) {
                    missing.remove(&chunk_idx);
                    if missing.is_empty() {
                        job.pending_by_peer.remove(&src);
                    }
                }
            }
        }
        Packet::Chat { msg_id, text } => {
            let ack = Packet::ChatAck { msg_id }.encode();
            let _ = socket.send_to(&ack, src);
            if !seen_chats.contains_key(&(src, msg_id)) {
                seen_chats.insert((src, msg_id), now);
                let sender_name = peers
                    .get(&src)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| src.to_string());
                let _ = chat_rx_tx.send(ReceivedChatEvent { sender_name, text });
            }
        }
        Packet::ChatAck { msg_id } => {
            if let Some(job) = outbound_chats.get_mut(&msg_id) {
                job.pending_peers.remove(&src);
            }
        }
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
    fn p2p_handshake_and_multichunk_sticker_transfer() {
        let base = std::env::temp_dir().join(format!("tailvoice_net_test_{}", std::process::id()));
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        let _ = std::fs::create_dir_all(&dir_a);
        let _ = std::fs::create_dir_all(&dir_b);

        let audio_a = AudioShared::new(AudioSettings::default());
        let audio_b = AudioShared::new(AudioSettings::default());
        let media_a = Arc::new(MediaLibrary::new(dir_a.clone(), dir_a.clone(), dir_a.clone()));
        let media_b = Arc::new(MediaLibrary::new(dir_b.clone(), dir_b.clone(), dir_b.clone()));

        let (_tx_a, rx_a) = crossbeam_channel::unbounded();
        let (_tx_b, rx_b) = crossbeam_channel::unbounded();
        let (st_tx_a, _st_rx_a) = crossbeam_channel::unbounded();
        let (st_tx_b, st_rx_b) = crossbeam_channel::unbounded();
        let (ch_tx_a, _ch_rx_a) = crossbeam_channel::unbounded();
        let (ch_tx_b, ch_rx_b) = crossbeam_channel::unbounded();

        let net_a = start_network(0, "Alice".into(), vec![], audio_a, media_a, rx_a, st_tx_a, ch_tx_a);
        let net_b = start_network(0, "Bob".into(), vec![], audio_b, media_b, rx_b, st_tx_b, ch_tx_b);
        assert!(net_a.bind_error.is_none());
        assert!(net_b.bind_error.is_none());

        net_a
            .cmd_tx
            .send(NetCommand::ConnectPeer {
                addr_str: format!("127.0.0.1:{}", net_b.bound_port),
                manual: true,
            })
            .unwrap();

        // Wait up to 2s for handshake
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

        // Generate a noisy >3KB PNG so it spans multiple 1100-byte UDP chunks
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
        assert!(png_bytes.len() > STICKER_CHUNK_SIZE * 2);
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
            wire_bytes: Arc::new(png_bytes),
        };
        net_a
            .cmd_tx
            .send(NetCommand::BroadcastSticker(sticker))
            .unwrap();

        let recv_ev = st_rx_b
            .recv_timeout(Duration::from_secs(3))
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
