use crate::codec::{resample_mono, TARGET_SAMPLE_RATE};
use crate::protocol::{FileKind, MAX_STICKER_BYTES};
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, GenericImageView};
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

const MAX_STICKER_DIM: u32 = 512;
const MAX_STICKER_WIRE_BYTES: usize = MAX_STICKER_BYTES as usize; // 10 MiB limit

#[derive(Clone, Debug)]
pub struct SoundEntry {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    /// Straight RGBA8 pixels.
    pub rgba: Vec<u8>,
    pub delay_ms: u32,
}

#[derive(Clone, Debug)]
pub struct DecodedSticker {
    pub hash: [u8; 32],
    pub label: String,
    pub ext: String,
    pub frames: Arc<Vec<DecodedFrame>>,
    pub wire_bytes: Arc<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct StickerEntry {
    pub name: String,
    pub path: PathBuf,
    pub ext: String,
}

#[derive(Clone, Debug)]
pub struct MediaItem {
    pub hash: [u8; 32],
    pub kind: FileKind,
    pub name: String,
    pub ext: String,
    pub size: u64,
    pub path: PathBuf,
}

pub struct MediaLibrary {
    sounds_dir: PathBuf,
    stickers_dir: PathBuf,
    cache_dir: PathBuf,
    media_dir: PathBuf,
    sound_cache: Mutex<HashMap<PathBuf, Arc<Vec<f32>>>>,
    sticker_by_path: Mutex<HashMap<PathBuf, DecodedSticker>>,
    sticker_by_hash: Mutex<HashMap<[u8; 32], DecodedSticker>>,
    inventory_cache: Mutex<Option<Vec<MediaItem>>>,
}

impl MediaLibrary {
    pub fn new(
        sounds_dir: PathBuf,
        stickers_dir: PathBuf,
        cache_dir: PathBuf,
        media_dir: PathBuf,
    ) -> Self {
        // Remove scratch files left behind by a previous crash or kill.
        if let Ok(entries) = fs::read_dir(&cache_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with(".incoming-") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Self {
            sounds_dir,
            stickers_dir,
            cache_dir,
            media_dir,
            sound_cache: Mutex::new(HashMap::new()),
            sticker_by_path: Mutex::new(HashMap::new()),
            sticker_by_hash: Mutex::new(HashMap::new()),
            inventory_cache: Mutex::new(None),
        }
    }

    pub fn cache_path_for(&self, hash: &[u8; 32], ext: &str) -> PathBuf {
        self.cache_dir.join(format!("{}.{}", hex_hash(hash), ext))
    }

    /// Scratch location for a file transfer that is still in progress. Chunks
    /// are written directly here so an arbitrarily large share never has to be
    /// buffered in memory.
    pub fn incoming_transfer_path(&self, hash: &[u8; 32], peer_port: u16) -> PathBuf {
        self.cache_dir
            .join(format!(".incoming-{}-{peer_port}.part", hex_hash(hash)))
    }

    fn invalidate_inventory(&self) {
        *self.inventory_cache.lock().unwrap() = None;
    }

    /// Returns every sound/sticker in the library together with its BLAKE3 hash.
    pub fn inventory(&self) -> Vec<MediaItem> {
        if let Some(cached) = self.inventory_cache.lock().unwrap().clone() {
            return cached;
        }
        let mut items = Vec::new();
        for entry in self.scan_sounds() {
            let Ok(bytes) = fs::read(&entry.path) else {
                continue;
            };
            let ext = entry
                .path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            items.push(MediaItem {
                hash: *blake3::hash(&bytes).as_bytes(),
                kind: FileKind::Sound,
                name: entry.name,
                ext,
                size: bytes.len() as u64,
                path: entry.path,
            });
        }
        for entry in self.scan_stickers() {
            if fs::metadata(&entry.path)
                .map(|meta| meta.len() > MAX_STICKER_BYTES)
                .unwrap_or(true)
            {
                continue;
            }
            let Ok(raw) = fs::read(&entry.path) else {
                continue;
            };
            // Stickers are transferred in normalized wire form, so the
            // inventory hash must refer to those exact bytes. Keep a copy in
            // the cache folder so `entry_for_hash` can serve it back.
            let Ok((wire, ext)) = normalize_sticker_wire_bytes(&raw, &entry.ext) else {
                continue;
            };
            if wire.len() > MAX_STICKER_WIRE_BYTES {
                continue;
            }
            let hash = *blake3::hash(&wire).as_bytes();
            let cache_path = self.cache_path_for(&hash, &ext);
            if !cache_path.exists() {
                let _ = fs::write(&cache_path, &wire);
            }
            items.push(MediaItem {
                hash,
                kind: FileKind::Sticker,
                name: entry.name,
                ext,
                size: wire.len() as u64,
                path: cache_path,
            });
        }
        items.sort_by_key(|item| item.name.to_lowercase());
        *self.inventory_cache.lock().unwrap() = Some(items.clone());
        items
    }

    pub fn has_hash(&self, hash: &[u8; 32]) -> bool {
        self.inventory().iter().any(|item| &item.hash == hash)
    }

    pub fn entry_for_hash(&self, hash: &[u8; 32]) -> Option<MediaItem> {
        self.inventory().into_iter().find(|item| &item.hash == hash)
    }

    pub fn scan_sounds(&self) -> Vec<SoundEntry> {
        let mut items = Vec::new();
        let Ok(entries) = fs::read_dir(&self.sounds_dir) else {
            return items;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if matches!(
                ext.as_str(),
                "wav" | "mp3" | "ogg" | "flac" | "m4a" | "aac" | "opus"
            ) {
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sound")
                    .to_string();
                items.push(SoundEntry { name, path });
            }
        }
        items.sort_by_key(|item| item.name.to_lowercase());
        items
    }

    pub fn scan_stickers(&self) -> Vec<StickerEntry> {
        let mut items = Vec::new();
        let Ok(entries) = fs::read_dir(&self.stickers_dir) else {
            return items;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "webp" | "gif"
            ) {
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sticker")
                    .to_string();
                items.push(StickerEntry { name, path, ext });
            }
        }
        items.sort_by_key(|item| item.name.to_lowercase());
        items
    }

    pub fn import_sound(&self, src: &Path) -> Result<PathBuf, String> {
        let file_name = src
            .file_name()
            .ok_or_else(|| "Invalid file name".to_string())?;
        let dest = unique_dest(&self.sounds_dir, file_name);
        fs::copy(src, &dest).map_err(|e| format!("Failed to copy sound: {e}"))?;
        self.invalidate_inventory();
        Ok(dest)
    }

    pub fn import_sticker(&self, src: &Path) -> Result<PathBuf, String> {
        let file_name = src
            .file_name()
            .ok_or_else(|| "Invalid file name".to_string())?;
        let meta = fs::metadata(src).map_err(|e| format!("Read sticker failed: {e}"))?;
        if meta.len() > MAX_STICKER_BYTES {
            return Err(format!(
                "Sticker too large ({} > 10 MB)",
                format_bytes(meta.len())
            ));
        }
        let dest = unique_dest(&self.stickers_dir, file_name);
        fs::copy(src, &dest).map_err(|e| format!("Failed to copy sticker: {e}"))?;
        self.invalidate_inventory();
        Ok(dest)
    }

    pub fn store_received_sticker_file(
        &self,
        name: &str,
        ext: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, String> {
        let file_name = safe_file_name(name, ext);
        let dest = unique_dest(&self.stickers_dir, std::ffi::OsStr::new(&file_name));
        fs::write(&dest, bytes).map_err(|e| format!("Save sticker failed: {e}"))?;
        self.invalidate_inventory();
        Ok(dest)
    }

    /// Move a fully received transfer from its scratch path into the library
    /// folder that matches its kind.
    pub fn adopt_received_file(
        &self,
        kind: FileKind,
        name: &str,
        ext: &str,
        temp_path: &Path,
    ) -> Result<PathBuf, String> {
        let dir = match kind {
            FileKind::Sound => &self.sounds_dir,
            FileKind::Sticker => &self.stickers_dir,
            FileKind::ChatMedia => &self.media_dir,
        };
        // Hosted-folder downloads arrive with a relative path as the label
        // ("mods/foo/bar" + ext "zip"). Preserve the folder structure under
        // the media dir, sanitizing every component (no "..", no roots).
        if kind == FileKind::ChatMedia && (name.contains('/') || name.contains('\\')) {
            let mut rel = PathBuf::new();
            for part in name.split(['/', '\\']) {
                let clean: String = part
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '(' | ')') {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let clean = clean.trim().trim_matches('.');
                if clean.is_empty() || clean == ".." {
                    continue;
                }
                rel.push(clean);
            }
            if !rel.as_os_str().is_empty() {
                let file_name = safe_file_name(
                    rel.file_stem().and_then(|s| s.to_str()).unwrap_or("file"),
                    ext,
                );
                rel.set_file_name(file_name);
                let dest_dir = dir.join(rel.parent().unwrap_or(Path::new("")));
                fs::create_dir_all(&dest_dir).map_err(|e| format!("Save file failed: {e}"))?;
                let dest = unique_dest(&dest_dir, std::ffi::OsStr::new(rel.file_name().unwrap()));
                if fs::rename(temp_path, &dest).is_err() {
                    fs::copy(temp_path, &dest).map_err(|e| format!("Save file failed: {e}"))?;
                    let _ = fs::remove_file(temp_path);
                }
                self.invalidate_inventory();
                return Ok(dest);
            }
        }
        let file_name = safe_file_name(name, ext);
        let dest = unique_dest(dir, std::ffi::OsStr::new(&file_name));
        if fs::rename(temp_path, &dest).is_err() {
            fs::copy(temp_path, &dest).map_err(|e| format!("Save file failed: {e}"))?;
            let _ = fs::remove_file(temp_path);
        }
        self.invalidate_inventory();
        Ok(dest)
    }

    pub fn delete_file(&self, path: &Path) -> Result<(), String> {
        fs::remove_file(path).map_err(|e| format!("Delete failed: {e}"))?;
        self.sound_cache.lock().unwrap().remove(path);
        self.sticker_by_path.lock().unwrap().remove(path);
        self.invalidate_inventory();
        Ok(())
    }

    /// Rename a soundboard clip while keeping its extension. The display name
    /// is capped so a very long title cannot push the card grid around.
    pub fn rename_sound(&self, path: &Path, new_name: &str) -> Result<PathBuf, String> {
        let stem = sanitize_label(new_name, 48);
        if stem.is_empty() {
            return Err("Enter a sound name first".into());
        }
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        let file_name = if ext.is_empty() {
            stem
        } else {
            format!("{stem}.{ext}")
        };
        let candidate = self.sounds_dir.join(&file_name);
        if candidate == path {
            return Ok(path.to_path_buf());
        }
        let dest = if candidate.exists() {
            unique_dest(&self.sounds_dir, std::ffi::OsStr::new(&file_name))
        } else {
            candidate
        };
        if fs::rename(path, &dest).is_err() {
            fs::copy(path, &dest).map_err(|e| format!("Rename failed: {e}"))?;
            let _ = fs::remove_file(path);
        }
        self.sound_cache.lock().unwrap().remove(path);
        self.invalidate_inventory();
        Ok(dest)
    }

    /// Load & decode a soundboard file to 48 kHz mono f32 (cached in memory).
    pub fn load_sound_pcm(&self, path: &Path) -> Result<Arc<Vec<f32>>, String> {
        if let Some(cached) = self.sound_cache.lock().unwrap().get(path) {
            return Ok(Arc::clone(cached));
        }
        let pcm = decode_audio_to_48k_mono(path)?;
        let arc = Arc::new(pcm);
        self.sound_cache
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), Arc::clone(&arc));
        Ok(arc)
    }

    /// Find first sound matching query (exact case-insensitive or substring).
    pub fn find_sound(&self, query: &str) -> Option<SoundEntry> {
        let q = query.trim().to_lowercase();
        let all = self.scan_sounds();
        all.iter()
            .find(|s| s.name.to_lowercase() == q)
            .or_else(|| all.iter().find(|s| s.name.to_lowercase().contains(&q)))
            .cloned()
    }

    /// Find first sticker matching query (exact case-insensitive or substring).
    pub fn find_sticker(&self, query: &str) -> Option<StickerEntry> {
        let q = query.trim().to_lowercase();
        let all = self.scan_stickers();
        all.iter()
            .find(|s| s.name.to_lowercase() == q)
            .or_else(|| all.iter().find(|s| s.name.to_lowercase().contains(&q)))
            .cloned()
    }

    pub fn load_sticker(&self, entry: &StickerEntry) -> Result<DecodedSticker, String> {
        if let Some(cached) = self.sticker_by_path.lock().unwrap().get(&entry.path) {
            return Ok(cached.clone());
        }
        let meta = fs::metadata(&entry.path).map_err(|e| format!("Read sticker failed: {e}"))?;
        if meta.len() > MAX_STICKER_BYTES {
            return Err(format!(
                "Sticker too large ({} > 10 MB)",
                format_bytes(meta.len())
            ));
        }
        let raw = fs::read(&entry.path).map_err(|e| format!("Read sticker failed: {e}"))?;
        let (wire_bytes, ext) = normalize_sticker_wire_bytes(&raw, &entry.ext)?;
        if wire_bytes.len() > MAX_STICKER_WIRE_BYTES {
            return Err(format!(
                "Sticker too large ({} KB > {} KB)",
                wire_bytes.len() / 1024,
                MAX_STICKER_WIRE_BYTES / 1024
            ));
        }
        let hash = *blake3::hash(&wire_bytes).as_bytes();
        let frames = decode_sticker_frames(&wire_bytes, &ext)?;
        let decoded = DecodedSticker {
            hash,
            label: entry.name.clone(),
            ext,
            frames: Arc::new(frames),
            wire_bytes: Arc::new(wire_bytes),
        };
        self.sticker_by_path
            .lock()
            .unwrap()
            .insert(entry.path.clone(), decoded.clone());
        self.sticker_by_hash
            .lock()
            .unwrap()
            .insert(hash, decoded.clone());
        Ok(decoded)
    }

    pub fn get_by_hash(&self, hash: &[u8; 32], label_override: &str) -> Option<DecodedSticker> {
        if let Some(st) = self.sticker_by_hash.lock().unwrap().get(hash).cloned() {
            let mut out = st;
            if !label_override.is_empty() {
                out.label = label_override.to_string();
            }
            return Some(out);
        }
        let hex = hex_hash(hash);
        for ext in ["png", "gif", "webp", "jpg", "jpeg", "jpe", "jfif"] {
            let p = self.cache_dir.join(format!("{hex}.{ext}"));
            if let Ok(bytes) = fs::read(&p) {
                if let Ok(frames) = decode_sticker_frames(&bytes, ext) {
                    let st = DecodedSticker {
                        hash: *hash,
                        label: label_override.to_string(),
                        ext: ext.to_string(),
                        frames: Arc::new(frames),
                        wire_bytes: Arc::new(bytes),
                    };
                    self.sticker_by_hash
                        .lock()
                        .unwrap()
                        .insert(*hash, st.clone());
                    return Some(st);
                }
            }
        }
        None
    }

    pub fn store_received_sticker(
        &self,
        hash: [u8; 32],
        ext: &str,
        label: &str,
        bytes: Vec<u8>,
    ) -> Result<DecodedSticker, String> {
        let actual = *blake3::hash(&bytes).as_bytes();
        if actual != hash {
            return Err("Sticker hash mismatch".into());
        }
        let safe_ext = match ext {
            "gif" | "png" | "webp" | "jpg" => ext,
            "jpeg" | "jpe" | "jfif" => "jpg",
            _ => "png",
        };
        let frames = decode_sticker_frames(&bytes, safe_ext)?;
        let cache_path = self
            .cache_dir
            .join(format!("{}.{}", hex_hash(&hash), safe_ext));
        let _ = fs::write(cache_path, &bytes);
        let decoded = DecodedSticker {
            hash,
            label: label.to_string(),
            ext: safe_ext.to_string(),
            frames: Arc::new(frames),
            wire_bytes: Arc::new(bytes),
        };
        self.sticker_by_hash
            .lock()
            .unwrap()
            .insert(hash, decoded.clone());
        Ok(decoded)
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn hex_hash(h: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in h {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Trim a user-supplied display label to something safe for a file stem.
fn sanitize_label(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    cleaned
        .trim()
        .trim_matches('.')
        .trim()
        .chars()
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

fn safe_file_name(name: &str, ext: &str) -> String {
    let stem: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = stem.trim().trim_matches('.').replace(' ', "_");
    let stem = if stem.is_empty() {
        "file".to_string()
    } else {
        stem
    };
    if ext.is_empty() {
        stem
    } else {
        format!("{stem}.{}", ext.trim_start_matches('.'))
    }
}

fn unique_dest(dir: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(file_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
    for i in 1..1000 {
        let name = if ext.is_empty() {
            format!("{stem}_{i}")
        } else {
            format!("{stem}_{i}.{ext}")
        };
        let c = dir.join(name);
        if !c.exists() {
            return c;
        }
    }
    dir.join(file_name)
}

fn normalize_sticker_wire_bytes(raw: &[u8], ext: &str) -> Result<(Vec<u8>, String), String> {
    if ext == "gif" {
        return Ok((raw.to_vec(), "gif".into()));
    }
    let img = image::load_from_memory(raw).map_err(|e| format!("Invalid image: {e}"))?;
    let (w, h) = img.dimensions();
    if w <= MAX_STICKER_DIM && h <= MAX_STICKER_DIM {
        let out_ext = match ext {
            "jpeg" | "jpe" | "jfif" => "jpg",
            other => other,
        };
        return Ok((raw.to_vec(), out_ext.to_string()));
    }
    let resized = resize_fit(img, MAX_STICKER_DIM);
    let mut png_bytes = Vec::new();
    resized
        .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .map_err(|e| format!("Encode PNG failed: {e}"))?;
    Ok((png_bytes, "png".into()))
}

fn resize_fit(img: DynamicImage, max_dim: u32) -> DynamicImage {
    let (w, h) = img.dimensions();
    if w <= max_dim && h <= max_dim {
        return img;
    }
    img.resize(max_dim, max_dim, FilterType::Lanczos3)
}

pub fn decode_sticker_frames(bytes: &[u8], ext: &str) -> Result<Vec<DecodedFrame>, String> {
    if ext == "gif" {
        let decoder =
            GifDecoder::new(Cursor::new(bytes)).map_err(|e| format!("GIF decode failed: {e}"))?;
        let frames = decoder
            .into_frames()
            .collect_frames()
            .map_err(|e| format!("GIF frames failed: {e}"))?;
        if !frames.is_empty() {
            let mut out = Vec::with_capacity(frames.len().min(90));
            for f in frames.into_iter().take(90) {
                let (num, den) = f.delay().numer_denom_ms();
                let delay_ms = num.checked_div(den).unwrap_or(80).max(20);
                let img = DynamicImage::ImageRgba8(f.into_buffer());
                let resized = resize_fit(img, MAX_STICKER_DIM);
                let rgba = resized.to_rgba8();
                out.push(DecodedFrame {
                    width: rgba.width(),
                    height: rgba.height(),
                    rgba: rgba.into_raw(),
                    delay_ms,
                });
            }
            return Ok(out);
        }
    }

    let img = image::load_from_memory(bytes).map_err(|e| format!("Image decode failed: {e}"))?;
    let resized = resize_fit(img, MAX_STICKER_DIM);
    let rgba = resized.to_rgba8();
    Ok(vec![DecodedFrame {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
        delay_ms: 1000,
    }])
}

fn decode_audio_to_48k_mono(path: &Path) -> Result<Vec<f32>, String> {
    let file = fs::File::open(path).map_err(|e| format!("Open audio failed: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("Unsupported audio format: {e}"))?;

    let mut format = probed.format;
    // Pick a real *audio* track: muxed MP4s (e.g. YouTube format 18) list
    // the H.264 video track first, and `default_track()` may return it —
    // building an audio decoder for it fails with "Audio codec error".
    // Audio tracks carry a sample rate + channel layout; video tracks don't.
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.sample_rate.is_some() && t.codec_params.channels.is_some())
        .or_else(|| format.tracks().iter().find(|t| t.codec_params.sample_rate.is_some()))
        .cloned()
        .or_else(|| format.default_track().cloned())
        .ok_or_else(|| "No audio track found".to_string())?;
    let track_id = track.id;
    let src_rate = track.codec_params.sample_rate.unwrap_or(TARGET_SAMPLE_RATE);

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("Audio codec error: {e}"))?;

    let mut mono = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    while let Ok(packet) = format.next_packet() {
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count().max(1);
        let frames = decoded.frames();
        if sample_buf.is_none() {
            sample_buf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
        }
        let buf = sample_buf.as_mut().unwrap();
        if buf.capacity() < frames * channels {
            *buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        }
        buf.copy_interleaved_ref(decoded);
        let interleaved = buf.samples();
        for ch_slice in interleaved.chunks_exact(channels) {
            let sum: f32 = ch_slice.iter().sum();
            mono.push((sum / channels as f32).clamp(-1.0, 1.0));
        }
    }

    if mono.is_empty() {
        return Err("Audio file produced no samples".into());
    }
    Ok(resample_mono(&mono, src_rate, TARGET_SAMPLE_RATE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    #[test]
    fn sticker_inventory_matches_wire_bytes() {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(600, 600, |x, y| {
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

        let dir = std::env::temp_dir().join(format!(
            "tailvoice_media_inventory_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let stickers = dir.join("stickers");
        let cache = dir.join("cache");
        fs::create_dir_all(&stickers).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(stickers.join("big.png"), &png_bytes).unwrap();

        let lib = MediaLibrary::new(
            dir.join("sounds"),
            stickers.clone(),
            cache,
            dir.join("media"),
        );
        let decoded = lib
            .load_sticker(&lib.scan_stickers().into_iter().next().unwrap())
            .unwrap();
        let item = lib.inventory().into_iter().next().unwrap();
        assert_eq!(item.kind, FileKind::Sticker);
        assert_eq!(item.hash, decoded.hash);
        assert_eq!(item.size, decoded.wire_bytes.len() as u64);
        assert_eq!(fs::read(&item.path).unwrap(), decoded.wire_bytes.as_slice());
        assert!(lib.has_hash(&decoded.hash));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jpeg_sticker_is_scanned_and_decoded() {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(24, 24, Rgba([10, 200, 80, 255]));
        let mut jpeg_bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut jpeg_bytes), image::ImageFormat::Jpeg)
            .unwrap();

        let dir =
            std::env::temp_dir().join(format!("tailvoice_media_jpeg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let stickers = dir.join("stickers");
        let cache = dir.join("cache");
        fs::create_dir_all(&stickers).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(stickers.join("photo.jpeg"), &jpeg_bytes).unwrap();

        let lib = MediaLibrary::new(dir.join("sounds"), stickers, cache, dir.join("media"));
        let entries = lib.scan_stickers();
        assert!(entries.iter().any(|entry| entry.name == "photo"));
        let decoded = lib.load_sticker(&entries[0]).unwrap();
        assert_eq!(decoded.ext, "jpg");
        assert_eq!(decoded.frames.len(), 1);
        assert_eq!(decoded.frames[0].width, 24);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_sound_keeps_extension_and_caps_name() {
        let dir = std::env::temp_dir().join(format!(
            "tailvoice_media_rename_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let sounds = dir.join("sounds");
        fs::create_dir_all(&sounds).unwrap();
        let original = sounds.join("old.wav");
        fs::write(&original, b"not real audio").unwrap();

        let lib = MediaLibrary::new(sounds.clone(), sounds.clone(), dir.clone(), dir.clone());
        let long = "x".repeat(80);
        let renamed = lib.rename_sound(&original, &long).unwrap();
        assert!(!original.exists());
        assert_eq!(renamed.extension().and_then(|s| s.to_str()), Some("wav"));
        assert_eq!(
            renamed
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap()
                .chars()
                .count(),
            48
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sticker_png_roundtrip_and_cache() {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(32, 32, Rgba([255, 100, 50, 255]));
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        let hash = *blake3::hash(&png_bytes).as_bytes();

        let dir = std::env::temp_dir().join(format!("tailvoice_media_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let lib = MediaLibrary::new(dir.clone(), dir.clone(), dir.clone(), dir.clone());
        let stored = lib
            .store_received_sticker(hash, "png", "gg", png_bytes)
            .unwrap();
        assert_eq!(stored.frames.len(), 1);
        assert_eq!(stored.frames[0].width, 32);

        let fetched = lib.get_by_hash(&hash, "gg2").unwrap();
        assert_eq!(fetched.label, "gg2");
        assert_eq!(fetched.hash, hash);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn muxed_mp4_decodes_audio_track_not_video() {
        // Regression: muxed MP4s (YouTube format 18) carry a video track;
        // decoding must select the audio track, not fail with a codec error.
        // Skips when ffmpeg is unavailable.
        let dir = std::env::temp_dir().join(format!("tailvoice_muxed_mp4_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mp4 = dir.join("clip.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args(["-y", "-f", "lavfi", "-i", "testsrc=duration=0.6:size=64x64:rate=5", "-f", "lavfi", "-i", "sine=frequency=440:duration=0.6", "-map", "0:v", "-map", "1:a", "-c:v", "mpeg4", "-c:a", "aac", "-shortest"])
            .arg(&mp4)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let ok = matches!(status, Ok(s) if s.success()) && mp4.is_file();
        if !ok {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        assert!(fs::metadata(&mp4).unwrap().len() > 1000, "ffmpeg fixture too small");
        let pcm = decode_audio_to_48k_mono(&mp4).expect("muxed mp4 audio should decode");
        assert!(pcm.len() > 4800, "expected ~0.6s of audio, got {} samples", pcm.len());
        let _ = fs::remove_dir_all(&dir);
    }
}
