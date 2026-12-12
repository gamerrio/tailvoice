use crate::codec::{resample_mono, TARGET_SAMPLE_RATE};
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

const MAX_STICKER_DIM: u32 = 256;
const MAX_STICKER_WIRE_BYTES: usize = 1024 * 1024; // 1 MiB safety cap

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

pub struct MediaLibrary {
    sounds_dir: PathBuf,
    stickers_dir: PathBuf,
    cache_dir: PathBuf,
    sound_cache: Mutex<HashMap<PathBuf, Arc<Vec<f32>>>>,
    sticker_by_path: Mutex<HashMap<PathBuf, DecodedSticker>>,
    sticker_by_hash: Mutex<HashMap<[u8; 32], DecodedSticker>>,
}

impl MediaLibrary {
    pub fn new(sounds_dir: PathBuf, stickers_dir: PathBuf, cache_dir: PathBuf) -> Self {
        Self {
            sounds_dir,
            stickers_dir,
            cache_dir,
            sound_cache: Mutex::new(HashMap::new()),
            sticker_by_path: Mutex::new(HashMap::new()),
            sticker_by_hash: Mutex::new(HashMap::new()),
        }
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
        items.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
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
            if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif") {
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sticker")
                    .to_string();
                items.push(StickerEntry { name, path, ext });
            }
        }
        items.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        items
    }

    pub fn import_sound(&self, src: &Path) -> Result<PathBuf, String> {
        let file_name = src
            .file_name()
            .ok_or_else(|| "Invalid file name".to_string())?;
        let dest = unique_dest(&self.sounds_dir, file_name);
        fs::copy(src, &dest).map_err(|e| format!("Failed to copy sound: {e}"))?;
        Ok(dest)
    }

    pub fn import_sticker(&self, src: &Path) -> Result<PathBuf, String> {
        let file_name = src
            .file_name()
            .ok_or_else(|| "Invalid file name".to_string())?;
        let dest = unique_dest(&self.stickers_dir, file_name);
        fs::copy(src, &dest).map_err(|e| format!("Failed to copy sticker: {e}"))?;
        Ok(dest)
    }

    pub fn delete_file(&self, path: &Path) -> Result<(), String> {
        fs::remove_file(path).map_err(|e| format!("Delete failed: {e}"))?;
        self.sound_cache.lock().unwrap().remove(path);
        self.sticker_by_path.lock().unwrap().remove(path);
        Ok(())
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
        for ext in ["png", "gif", "webp", "jpg"] {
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
            _ => "png",
        };
        let frames = decode_sticker_frames(&bytes, safe_ext)?;
        let cache_path = self.cache_dir.join(format!("{}.{}", hex_hash(&hash), safe_ext));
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

fn hex_hash(h: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in h {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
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
    if w <= MAX_STICKER_DIM && h <= MAX_STICKER_DIM && raw.len() <= 160 * 1024 {
        let out_ext = if ext == "jpeg" { "jpg" } else { ext };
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
        let decoder = GifDecoder::new(Cursor::new(bytes))
            .map_err(|e| format!("GIF decode failed: {e}"))?;
        let frames = decoder
            .into_frames()
            .collect_frames()
            .map_err(|e| format!("GIF frames failed: {e}"))?;
        if !frames.is_empty() {
            let mut out = Vec::with_capacity(frames.len().min(90));
            for f in frames.into_iter().take(90) {
                let (num, den) = f.delay().numer_denom_ms();
                let delay_ms = if den == 0 { 80 } else { (num / den).max(20) };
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
    let track = format
        .default_track()
        .ok_or_else(|| "No audio track found".to_string())?;
    let track_id = track.id;
    let src_rate = track
        .codec_params
        .sample_rate
        .unwrap_or(TARGET_SAMPLE_RATE);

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
        let lib = MediaLibrary::new(dir.clone(), dir.clone(), dir.clone());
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
}
