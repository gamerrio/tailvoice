use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const PROTOCOL_MAGIC: [u8; 4] = *b"TVP2";
pub const FILE_CHUNK_SIZE: usize = 1100;
/// Hard cap for stickers (10 MiB). Soundboard and chat media have no cap.
pub const MAX_STICKER_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioKind {
    Voice = 0,
    Soundboard = 1,
    /// System audio captured while screen-sharing (games, movies, tabs).
    Screen = 2,
}

impl AudioKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Voice),
            1 => Some(Self::Soundboard),
            2 => Some(Self::Screen),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FileKind {
    Sticker = 0,
    Sound = 1,
    ChatMedia = 2,
}

impl FileKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Sticker),
            1 => Some(Self::Sound),
            2 => Some(Self::ChatMedia),
            _ => None,
        }
    }

    pub fn is_image_name(name: &str) -> bool {
        let ext = name
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        matches!(
            ext.as_str(),
            "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "gif" | "webp" | "bmp"
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerGossipEntry {
    pub addr: SocketAddr,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Packet {
    /// Keepalive / initial handshake with our display name.
    Hello { name: String },
    /// Response to Hello.
    HelloAck { name: String },
    /// Gossip list of known active peers so the P2P mesh auto-connects.
    PeerList { peers: Vec<PeerGossipEntry> },
    /// Real-time IMA-ADPCM audio frame (voice or soundboard).
    Audio {
        kind: AudioKind,
        seq: u32,
        adpcm: Vec<u8>,
    },
    /// Announce a file transfer (sticker, sound, or chat media).
    FileAnnounce {
        hash: [u8; 32],
        kind: FileKind,
        total_bytes: u64,
        total_chunks: u32,
        ext: String,
        label: String,
    },
    /// Reply to FileAnnounce indicating whether the peer needs the binary chunks.
    FileHave { hash: [u8; 32], need_data: bool },
    /// One chunk of a file.
    FileChunk {
        hash: [u8; 32],
        chunk_idx: u32,
        total_chunks: u32,
        data: Vec<u8>,
    },
    /// Acknowledge receipt of a file chunk.
    FileChunkAck { hash: [u8; 32], chunk_idx: u32 },
    /// Reliable peer-to-peer chat message.
    Chat { msg_id: u64, text: String },
    /// Acknowledge receipt of a chat message.
    ChatAck { msg_id: u64 },
    /// One item of a peer's sound/sticker inventory (auto-sync).
    InventoryItem {
        hash: [u8; 32],
        kind: FileKind,
        total_bytes: u64,
        ext: String,
        name: String,
    },
    /// Round-trip latency probe.
    Ping { nonce: u64 },
    /// Response to a latency probe.
    Pong { nonce: u64 },
    /// Screen-share presence: repeated on connect/toggle, UDP so loss is fine.
    ScreenState {
        sharing: bool,
        video: bool,
        width: u16,
        height: u16,
    },
    /// One fragment of an H.264 access unit. Frames are fire-and-forget:
    /// an incomplete frame is dropped whole when the next one arrives.
    ScreenFrame {
        frame_id: u32,
        chunk_idx: u16,
        total_chunks: u16,
        keyframe: bool,
        width: u16,
        height: u16,
        data: Vec<u8>,
    },
    /// A peer's hosted-file catalog (Files tab). Sent in batches; `complete`
    /// marks the last batch so receivers replace, not append.
    HostedFiles {
        files: Vec<(String, u64)>,
        complete: bool,
    },
    /// Ask a peer to send one hosted file (by its advertised relative name)
    /// back over the normal FileAnnounce/FileChunk transfer.
    HostDownloadRequest { name: String },
    /// Shared group-music control. `action` is one of the MUSIC_* constants.
    MusicControl {
        seq: u64,
        action: u8,
        video_id: String,
        title: String,
        position_ms: u64,
        duration_ms: u64,
        sent_at_ms: u64,
    },
}

pub const MUSIC_LOAD: u8 = 0;
pub const MUSIC_PLAY: u8 = 1;
pub const MUSIC_PAUSE: u8 = 2;
pub const MUSIC_SEEK: u8 = 3;
pub const MUSIC_STOP: u8 = 4;

fn write_str(buf: &mut Vec<u8>, s: &str, max_len: usize) {
    let bytes = s.as_bytes();
    let len = bytes.len().min(max_len).min(255);
    buf.push(len as u8);
    buf.extend_from_slice(&bytes[..len]);
}

fn read_str(data: &[u8], pos: &mut usize) -> Option<String> {
    let len = *data.get(*pos)? as usize;
    *pos += 1;
    let slice = data.get(*pos..*pos + len)?;
    *pos += len;
    Some(String::from_utf8_lossy(slice).into_owned())
}

fn write_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn read_u32(data: &[u8], pos: &mut usize) -> Option<u32> {
    let b = data.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(u32::from_le_bytes(b.try_into().ok()?))
}

fn write_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn read_u16(data: &[u8], pos: &mut usize) -> Option<u16> {
    let b = data.get(*pos..*pos + 2)?;
    *pos += 2;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u64(data: &[u8], pos: &mut usize) -> Option<u64> {
    let b = data.get(*pos..*pos + 8)?;
    *pos += 8;
    Some(u64::from_le_bytes(b.try_into().ok()?))
}

fn write_sockaddr(buf: &mut Vec<u8>, addr: SocketAddr) {
    match addr {
        SocketAddr::V4(v4) => {
            buf.push(4);
            buf.extend_from_slice(&v4.ip().octets());
            buf.extend_from_slice(&v4.port().to_le_bytes());
        }
        SocketAddr::V6(v6) => {
            buf.push(6);
            buf.extend_from_slice(&v6.ip().octets());
            buf.extend_from_slice(&v6.port().to_le_bytes());
        }
    }
}

fn read_sockaddr(data: &[u8], pos: &mut usize) -> Option<SocketAddr> {
    let family = *data.get(*pos)?;
    *pos += 1;
    match family {
        4 => {
            let b = data.get(*pos..*pos + 6)?;
            *pos += 6;
            let ip = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
            let port = u16::from_le_bytes([b[4], b[5]]);
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        6 => {
            let b = data.get(*pos..*pos + 18)?;
            *pos += 18;
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&b[..16]);
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_le_bytes([b[16], b[17]]);
            Some(SocketAddr::new(IpAddr::V6(ip), port))
        }
        _ => None,
    }
}

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&PROTOCOL_MAGIC);
        match self {
            Packet::Hello { name } => {
                buf.push(1);
                write_str(&mut buf, name, 48);
            }
            Packet::HelloAck { name } => {
                buf.push(2);
                write_str(&mut buf, name, 48);
            }
            Packet::PeerList { peers } => {
                buf.push(3);
                let count = peers.len().min(32) as u8;
                buf.push(count);
                for p in peers.iter().take(32) {
                    write_sockaddr(&mut buf, p.addr);
                    write_str(&mut buf, &p.name, 48);
                }
            }
            Packet::Audio { kind, seq, adpcm } => {
                buf.push(4);
                buf.push(*kind as u8);
                write_u32(&mut buf, *seq);
                let len = adpcm.len().min(u16::MAX as usize) as u16;
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(&adpcm[..len as usize]);
            }
            Packet::FileAnnounce {
                hash,
                kind,
                total_bytes,
                total_chunks,
                ext,
                label,
            } => {
                buf.push(5);
                buf.extend_from_slice(hash);
                buf.push(*kind as u8);
                write_u64(&mut buf, *total_bytes);
                write_u32(&mut buf, *total_chunks);
                write_str(&mut buf, ext, 16);
                write_str(&mut buf, label, 160);
            }
            Packet::FileHave { hash, need_data } => {
                buf.push(6);
                buf.extend_from_slice(hash);
                buf.push(u8::from(*need_data));
            }
            Packet::FileChunk {
                hash,
                chunk_idx,
                total_chunks,
                data,
            } => {
                buf.push(7);
                buf.extend_from_slice(hash);
                write_u32(&mut buf, *chunk_idx);
                write_u32(&mut buf, *total_chunks);
                let len = data.len().min(u16::MAX as usize) as u16;
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(&data[..len as usize]);
            }
            Packet::FileChunkAck { hash, chunk_idx } => {
                buf.push(8);
                buf.extend_from_slice(hash);
                write_u32(&mut buf, *chunk_idx);
            }
            Packet::Chat { msg_id, text } => {
                buf.push(9);
                write_u64(&mut buf, *msg_id);
                let bytes = text.as_bytes();
                let len = bytes.len().min(4000) as u16;
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(&bytes[..len as usize]);
            }
            Packet::ChatAck { msg_id } => {
                buf.push(10);
                write_u64(&mut buf, *msg_id);
            }
            Packet::InventoryItem {
                hash,
                kind,
                total_bytes,
                ext,
                name,
            } => {
                buf.push(11);
                buf.extend_from_slice(hash);
                buf.push(*kind as u8);
                write_u64(&mut buf, *total_bytes);
                write_str(&mut buf, ext, 16);
                write_str(&mut buf, name, 160);
            }
            Packet::Ping { nonce } => {
                buf.push(12);
                write_u64(&mut buf, *nonce);
            }
            Packet::Pong { nonce } => {
                buf.push(13);
                write_u64(&mut buf, *nonce);
            }
            Packet::ScreenState {
                sharing,
                video,
                width,
                height,
            } => {
                buf.push(14);
                buf.push(u8::from(*sharing));
                buf.push(u8::from(*video));
                buf.extend_from_slice(&width.to_le_bytes());
                buf.extend_from_slice(&height.to_le_bytes());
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
                buf.push(15);
                write_u32(&mut buf, *frame_id);
                buf.extend_from_slice(&chunk_idx.to_le_bytes());
                buf.extend_from_slice(&total_chunks.to_le_bytes());
                buf.push(u8::from(*keyframe));
                buf.extend_from_slice(&width.to_le_bytes());
                buf.extend_from_slice(&height.to_le_bytes());
                let len = data.len().min(u16::MAX as usize) as u16;
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(&data[..len as usize]);
            }
            Packet::HostedFiles { files, complete } => {
                buf.push(17);
                buf.push(u8::from(*complete));
                let count = files.len().min(u16::MAX as usize) as u16;
                buf.extend_from_slice(&count.to_le_bytes());
                for (name, size) in files.iter().take(count as usize) {
                    write_str(&mut buf, name, 255);
                    write_u64(&mut buf, *size);
                }
            }
            Packet::HostDownloadRequest { name } => {
                buf.push(18);
                write_str(&mut buf, name, 255);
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
                buf.push(16);
                write_u64(&mut buf, *seq);
                buf.push(*action);
                write_str(&mut buf, video_id, 64);
                write_str(&mut buf, title, 255);
                write_u64(&mut buf, *position_ms);
                write_u64(&mut buf, *duration_ms);
                write_u64(&mut buf, *sent_at_ms);
            }
        }
        buf
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 5 || bytes[..4] != PROTOCOL_MAGIC {
            return None;
        }
        let kind = bytes[4];
        let mut pos = 5;
        match kind {
            1 => {
                let name = read_str(bytes, &mut pos)?;
                Some(Packet::Hello { name })
            }
            2 => {
                let name = read_str(bytes, &mut pos)?;
                Some(Packet::HelloAck { name })
            }
            3 => {
                let count = *bytes.get(pos)? as usize;
                pos += 1;
                let mut peers = Vec::with_capacity(count);
                for _ in 0..count {
                    let addr = read_sockaddr(bytes, &mut pos)?;
                    let name = read_str(bytes, &mut pos)?;
                    peers.push(PeerGossipEntry { addr, name });
                }
                Some(Packet::PeerList { peers })
            }
            4 => {
                let ak = AudioKind::from_u8(*bytes.get(pos)?)?;
                pos += 1;
                let seq = read_u32(bytes, &mut pos)?;
                let len_b = bytes.get(pos..pos + 2)?;
                pos += 2;
                let len = u16::from_le_bytes([len_b[0], len_b[1]]) as usize;
                let adpcm = bytes.get(pos..pos + len)?.to_vec();
                Some(Packet::Audio {
                    kind: ak,
                    seq,
                    adpcm,
                })
            }
            5 => {
                let hash = read_hash(bytes, &mut pos)?;
                let kind = FileKind::from_u8(*bytes.get(pos)?)?;
                pos += 1;
                let total_bytes = read_u64(bytes, &mut pos)?;
                let total_chunks = read_u32(bytes, &mut pos)?;
                let ext = read_str(bytes, &mut pos)?;
                let label = read_str(bytes, &mut pos)?;
                Some(Packet::FileAnnounce {
                    hash,
                    kind,
                    total_bytes,
                    total_chunks,
                    ext,
                    label,
                })
            }
            6 => {
                let hash = read_hash(bytes, &mut pos)?;
                let need_data = *bytes.get(pos)? != 0;
                Some(Packet::FileHave { hash, need_data })
            }
            7 => {
                let hash = read_hash(bytes, &mut pos)?;
                let chunk_idx = read_u32(bytes, &mut pos)?;
                let total_chunks = read_u32(bytes, &mut pos)?;
                let len_b = bytes.get(pos..pos + 2)?;
                pos += 2;
                let len = u16::from_le_bytes([len_b[0], len_b[1]]) as usize;
                let data = bytes.get(pos..pos + len)?.to_vec();
                Some(Packet::FileChunk {
                    hash,
                    chunk_idx,
                    total_chunks,
                    data,
                })
            }
            8 => {
                let hash = read_hash(bytes, &mut pos)?;
                let chunk_idx = read_u32(bytes, &mut pos)?;
                Some(Packet::FileChunkAck { hash, chunk_idx })
            }
            9 => {
                let msg_id = read_u64(bytes, &mut pos)?;
                let len_b = bytes.get(pos..pos + 2)?;
                pos += 2;
                let len = u16::from_le_bytes([len_b[0], len_b[1]]) as usize;
                let text = String::from_utf8_lossy(bytes.get(pos..pos + len)?).into_owned();
                Some(Packet::Chat { msg_id, text })
            }
            10 => {
                let msg_id = read_u64(bytes, &mut pos)?;
                Some(Packet::ChatAck { msg_id })
            }
            11 => {
                let hash = read_hash(bytes, &mut pos)?;
                let kind = FileKind::from_u8(*bytes.get(pos)?)?;
                pos += 1;
                let total_bytes = read_u64(bytes, &mut pos)?;
                let ext = read_str(bytes, &mut pos)?;
                let name = read_str(bytes, &mut pos)?;
                Some(Packet::InventoryItem {
                    hash,
                    kind,
                    total_bytes,
                    ext,
                    name,
                })
            }
            12 => Some(Packet::Ping {
                nonce: read_u64(bytes, &mut pos)?,
            }),
            13 => Some(Packet::Pong {
                nonce: read_u64(bytes, &mut pos)?,
            }),
            14 => {
                let sharing = *bytes.get(pos)? != 0;
                pos += 1;
                let video = *bytes.get(pos)? != 0;
                pos += 1;
                let w = read_u16(bytes, &mut pos)?;
                let h = read_u16(bytes, &mut pos)?;
                Some(Packet::ScreenState {
                    sharing,
                    video,
                    width: w,
                    height: h,
                })
            }
            15 => {
                let frame_id = read_u32(bytes, &mut pos)?;
                let chunk_idx = read_u16(bytes, &mut pos)?;
                let total_chunks = read_u16(bytes, &mut pos)?;
                let keyframe = *bytes.get(pos)? != 0;
                pos += 1;
                let width = read_u16(bytes, &mut pos)?;
                let height = read_u16(bytes, &mut pos)?;
                let len_b = bytes.get(pos..pos + 2)?;
                pos += 2;
                let len = u16::from_le_bytes([len_b[0], len_b[1]]) as usize;
                let data = bytes.get(pos..pos + len)?.to_vec();
                Some(Packet::ScreenFrame {
                    frame_id,
                    chunk_idx,
                    total_chunks,
                    keyframe,
                    width,
                    height,
                    data,
                })
            }
            17 => {
                let complete = *bytes.get(pos)? != 0;
                pos += 1;
                let count_b = bytes.get(pos..pos + 2)?;
                pos += 2;
                let count = u16::from_le_bytes([count_b[0], count_b[1]]) as usize;
                let mut files = Vec::with_capacity(count);
                for _ in 0..count {
                    let name = read_str(bytes, &mut pos)?;
                    let size = read_u64(bytes, &mut pos)?;
                    files.push((name, size));
                }
                Some(Packet::HostedFiles { files, complete })
            }
            18 => {
                let name = read_str(bytes, &mut pos)?;
                Some(Packet::HostDownloadRequest { name })
            }
            16 => {
                let seq = read_u64(bytes, &mut pos)?;
                let action = *bytes.get(pos)?;
                pos += 1;
                let video_id = read_str(bytes, &mut pos)?;
                let title = read_str(bytes, &mut pos)?;
                let position_ms = read_u64(bytes, &mut pos)?;
                let duration_ms = read_u64(bytes, &mut pos)?;
                let sent_at_ms = read_u64(bytes, &mut pos)?;
                Some(Packet::MusicControl {
                    seq,
                    action,
                    video_id,
                    title,
                    position_ms,
                    duration_ms,
                    sent_at_ms,
                })
            }
            _ => None,
        }
    }
}

fn read_hash(data: &[u8], pos: &mut usize) -> Option<[u8; 32]> {
    let b = data.get(*pos..*pos + 32)?;
    *pos += 32;
    let mut hash = [0u8; 32];
    hash.copy_from_slice(b);
    Some(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_packets() {
        let pkts = vec![
            Packet::Hello { name: "Rio".into() },
            Packet::PeerList {
                peers: vec![PeerGossipEntry {
                    addr: "100.64.0.12:47777".parse().unwrap(),
                    name: "Alex".into(),
                }],
            },
            Packet::Audio {
                kind: AudioKind::Soundboard,
                seq: 42,
                adpcm: vec![1, 2, 3, 4, 5],
            },
            Packet::FileAnnounce {
                hash: [7u8; 32],
                kind: FileKind::Sticker,
                total_bytes: 12_345,
                total_chunks: 12,
                ext: "png".into(),
                label: "gg".into(),
            },
            Packet::FileChunk {
                hash: [9u8; 32],
                chunk_idx: 3,
                total_chunks: 10,
                data: vec![0xAA, 0xBB],
            },
            Packet::Chat {
                msg_id: 987654321,
                text: "rush B!".into(),
            },
            Packet::ChatAck { msg_id: 987654321 },
            Packet::InventoryItem {
                hash: [4u8; 32],
                kind: FileKind::Sound,
                total_bytes: 555_000,
                ext: "mp3".into(),
                name: "airhorn".into(),
            },
            Packet::HostedFiles {
                files: vec![("mods/foo/bar.zip".into(), 12345), ("readme.txt".into(), 42)],
                complete: true,
            },
            Packet::HostDownloadRequest { name: "mods/foo/bar.zip".into() },
            Packet::Ping { nonce: 0xDEAD_BEEF },
            Packet::Pong { nonce: 0xDEAD_BEEF },
            Packet::ScreenState {
                sharing: true,
                video: true,
                width: 1280,
                height: 720,
            },
            Packet::ScreenFrame {
                frame_id: 77,
                chunk_idx: 1,
                total_chunks: 3,
                keyframe: true,
                width: 1280,
                height: 720,
                data: vec![0x00, 0x00, 0x01, 0x67, 0xAA],
            },
            Packet::MusicControl {
                seq: 9,
                action: MUSIC_PLAY,
                video_id: "dQw4w9WgXcQ".into(),
                title: "a song".into(),
                position_ms: 1234,
                duration_ms: 213_000,
                sent_at_ms: 1_700_000_000_000,
            },
        ];

        for pkt in pkts {
            let enc = pkt.encode();
            let dec = Packet::decode(&enc).expect("decode failed");
            assert_eq!(pkt, dec);
        }
    }
}
