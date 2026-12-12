use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const PROTOCOL_MAGIC: [u8; 4] = *b"TVP1";
pub const STICKER_CHUNK_SIZE: usize = 1100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioKind {
    Voice = 0,
    Soundboard = 1,
}

impl AudioKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Voice),
            1 => Some(Self::Soundboard),
            _ => None,
        }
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
    /// Announce a sticker broadcast (if peer has `hash` cached, it displays immediately & acks with `need=false`).
    StickerAnnounce {
        hash: [u8; 32],
        total_bytes: u32,
        total_chunks: u16,
        ext: String,
        label: String,
    },
    /// Reply to StickerAnnounce indicating whether the peer needs the binary chunks.
    StickerHave { hash: [u8; 32], need_data: bool },
    /// One chunk of a sticker image/GIF.
    StickerChunk {
        hash: [u8; 32],
        chunk_idx: u16,
        total_chunks: u16,
        data: Vec<u8>,
    },
    /// Acknowledge receipt of a sticker chunk.
    StickerChunkAck { hash: [u8; 32], chunk_idx: u16 },
    /// Reliable peer-to-peer chat message.
    Chat { msg_id: u64, text: String },
    /// Acknowledge receipt of a chat message.
    ChatAck { msg_id: u64 },
}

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
                buf.extend_from_slice(&seq.to_le_bytes());
                let len = adpcm.len().min(u16::MAX as usize) as u16;
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(&adpcm[..len as usize]);
            }
            Packet::StickerAnnounce {
                hash,
                total_bytes,
                total_chunks,
                ext,
                label,
            } => {
                buf.push(5);
                buf.extend_from_slice(hash);
                buf.extend_from_slice(&total_bytes.to_le_bytes());
                buf.extend_from_slice(&total_chunks.to_le_bytes());
                write_str(&mut buf, ext, 12);
                write_str(&mut buf, label, 64);
            }
            Packet::StickerHave { hash, need_data } => {
                buf.push(6);
                buf.extend_from_slice(hash);
                buf.push(u8::from(*need_data));
            }
            Packet::StickerChunk {
                hash,
                chunk_idx,
                total_chunks,
                data,
            } => {
                buf.push(7);
                buf.extend_from_slice(hash);
                buf.extend_from_slice(&chunk_idx.to_le_bytes());
                buf.extend_from_slice(&total_chunks.to_le_bytes());
                let len = data.len().min(u16::MAX as usize) as u16;
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(&data[..len as usize]);
            }
            Packet::StickerChunkAck { hash, chunk_idx } => {
                buf.push(8);
                buf.extend_from_slice(hash);
                buf.extend_from_slice(&chunk_idx.to_le_bytes());
            }
            Packet::Chat { msg_id, text } => {
                buf.push(9);
                buf.extend_from_slice(&msg_id.to_le_bytes());
                let bytes = text.as_bytes();
                let len = bytes.len().min(1000) as u16;
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(&bytes[..len as usize]);
            }
            Packet::ChatAck { msg_id } => {
                buf.push(10);
                buf.extend_from_slice(&msg_id.to_le_bytes());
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
                let seq_b = bytes.get(pos..pos + 4)?;
                pos += 4;
                let seq = u32::from_le_bytes([seq_b[0], seq_b[1], seq_b[2], seq_b[3]]);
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
                let hash_b = bytes.get(pos..pos + 32)?;
                pos += 32;
                let mut hash = [0u8; 32];
                hash.copy_from_slice(hash_b);
                let tb = bytes.get(pos..pos + 4)?;
                pos += 4;
                let total_bytes = u32::from_le_bytes([tb[0], tb[1], tb[2], tb[3]]);
                let tc = bytes.get(pos..pos + 2)?;
                pos += 2;
                let total_chunks = u16::from_le_bytes([tc[0], tc[1]]);
                let ext = read_str(bytes, &mut pos)?;
                let label = read_str(bytes, &mut pos)?;
                Some(Packet::StickerAnnounce {
                    hash,
                    total_bytes,
                    total_chunks,
                    ext,
                    label,
                })
            }
            6 => {
                let hash_b = bytes.get(pos..pos + 32)?;
                pos += 32;
                let mut hash = [0u8; 32];
                hash.copy_from_slice(hash_b);
                let need_data = *bytes.get(pos)? != 0;
                Some(Packet::StickerHave { hash, need_data })
            }
            7 => {
                let hash_b = bytes.get(pos..pos + 32)?;
                pos += 32;
                let mut hash = [0u8; 32];
                hash.copy_from_slice(hash_b);
                let ci = bytes.get(pos..pos + 2)?;
                pos += 2;
                let chunk_idx = u16::from_le_bytes([ci[0], ci[1]]);
                let tc = bytes.get(pos..pos + 2)?;
                pos += 2;
                let total_chunks = u16::from_le_bytes([tc[0], tc[1]]);
                let len_b = bytes.get(pos..pos + 2)?;
                pos += 2;
                let len = u16::from_le_bytes([len_b[0], len_b[1]]) as usize;
                let data = bytes.get(pos..pos + len)?.to_vec();
                Some(Packet::StickerChunk {
                    hash,
                    chunk_idx,
                    total_chunks,
                    data,
                })
            }
            8 => {
                let hash_b = bytes.get(pos..pos + 32)?;
                pos += 32;
                let mut hash = [0u8; 32];
                hash.copy_from_slice(hash_b);
                let ci = bytes.get(pos..pos + 2)?;
                let chunk_idx = u16::from_le_bytes([ci[0], ci[1]]);
                Some(Packet::StickerChunkAck { hash, chunk_idx })
            }
            9 => {
                let id_b = bytes.get(pos..pos + 8)?;
                pos += 8;
                let msg_id = u64::from_le_bytes(id_b.try_into().ok()?);
                let len_b = bytes.get(pos..pos + 2)?;
                pos += 2;
                let len = u16::from_le_bytes([len_b[0], len_b[1]]) as usize;
                let text = String::from_utf8_lossy(bytes.get(pos..pos + len)?).into_owned();
                Some(Packet::Chat { msg_id, text })
            }
            10 => {
                let id_b = bytes.get(pos..pos + 8)?;
                let msg_id = u64::from_le_bytes(id_b.try_into().ok()?);
                Some(Packet::ChatAck { msg_id })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_packets() {
        let pkts = vec![
            Packet::Hello {
                name: "Rio".into(),
            },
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
            Packet::StickerAnnounce {
                hash: [7u8; 32],
                total_bytes: 12345,
                total_chunks: 12,
                ext: "png".into(),
                label: "gg".into(),
            },
            Packet::StickerChunk {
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
        ];

        for pkt in pkts {
            let enc = pkt.encode();
            let dec = Packet::decode(&enc).expect("decode failed");
            assert_eq!(pkt, dec);
        }
    }
}
