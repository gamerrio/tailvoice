#[cfg(target_os = "linux")]
pub mod wayland;

use crate::config::OverlayCorner;
use crate::media::{DecodedFrame, DecodedSticker};
use serde::Serialize;
use std::io::Cursor;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Small local base64 encoder (data URLs for overlay sticker frames) so we
/// don't need a new dependency just for the overlay window.
fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

fn frame_data_url(frame: &DecodedFrame) -> Option<String> {
    let img = image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba.clone())?;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(format!("data:image/png;base64,{}", base64_encode(&png)))
}

#[derive(Clone, Debug)]
pub struct StickerToast {
    pub id: u64,
    pub sender_name: String,
    pub sticker: DecodedSticker,
    /// PNG data URLs, one per frame (encoded once at push time).
    pub frames_data: Vec<String>,
    pub delays_ms: Vec<u32>,
    pub shown_at: Instant,
    pub duration: Duration,
}

#[derive(Clone, Debug)]
pub struct ChatToast {
    pub id: u64,
    pub sender_name: String,
    pub text: String,
    pub shown_at: Instant,
    pub duration: Duration,
}

impl ChatToast {
    pub fn is_expired(&self, now: Instant) -> bool {
        now.duration_since(self.shown_at) >= self.duration
    }
    pub fn remaining_ms(&self, now: Instant) -> u64 {
        self.duration
            .saturating_sub(now.duration_since(self.shown_at))
            .as_millis() as u64
    }
}

/// Serializable snapshot consumed by the overlay window (ui/overlay.js).
#[derive(Serialize, Clone)]
pub struct OverlayChatView {
    pub id: u64,
    pub sender: String,
    pub text: String,
    pub remaining_ms: u64,
}

#[derive(Serialize, Clone)]
pub struct OverlayStickerView {
    pub id: u64,
    pub sender: String,
    pub frames: Vec<String>,
    pub delays_ms: Vec<u32>,
    pub remaining_ms: u64,
}

#[derive(Serialize, Clone)]
pub struct OverlayView {
    pub enabled: bool,
    pub corner: String,
    pub size: u32,
    pub margin: i32,
    pub chats: Vec<OverlayChatView>,
    pub stickers: Vec<OverlayStickerView>,
}

impl StickerToast {
    pub fn is_expired(&self, now: Instant) -> bool {
        now.duration_since(self.shown_at) >= self.duration
    }

    pub fn alpha(&self, now: Instant) -> f32 {
        let elapsed = now.duration_since(self.shown_at).as_secs_f32();
        let total = self.duration.as_secs_f32().max(0.5);
        let fade_in = (elapsed / 0.14).min(1.0);
        let fade_out = ((total - elapsed) / 0.35).clamp(0.0, 1.0);
        fade_in.min(fade_out)
    }

    pub fn current_frame(&self, now: Instant) -> Option<&DecodedFrame> {
        let frames = &self.sticker.frames;
        if frames.is_empty() {
            return None;
        }
        if frames.len() == 1 {
            return Some(&frames[0]);
        }
        let total_ms: u64 = frames.iter().map(|f| f.delay_ms.max(20) as u64).sum();
        if total_ms == 0 {
            return Some(&frames[0]);
        }
        let mut cursor = (now.duration_since(self.shown_at).as_millis() as u64) % total_ms;
        for f in frames.iter() {
            let d = f.delay_ms.max(20) as u64;
            if cursor < d {
                return Some(f);
            }
            cursor -= d;
        }
        Some(&frames[0])
    }
}

#[derive(Clone, Debug)]
pub struct OverlaySettings {
    pub enabled: bool,
    pub corner: OverlayCorner,
    pub size: u32,
    pub margin: i32,
    pub duration_ms: u64,
}

pub struct OverlayShared {
    pub inner: Mutex<OverlayInner>,
    pub wakeup: Condvar,
}

pub struct OverlayInner {
    pub toasts: Vec<StickerToast>,
    pub chats: Vec<ChatToast>,
    pub settings: OverlaySettings,
    pub wayland_active: bool,
    pub wayland_error: Option<String>,
    pub revision: u64,
    pub next_id: u64,
}

impl OverlayShared {
    pub fn new(settings: OverlaySettings) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(OverlayInner {
                toasts: Vec::new(),
                chats: Vec::new(),
                settings,
                wayland_active: false,
                wayland_error: None,
                revision: 0,
                next_id: 1,
            }),
            wakeup: Condvar::new(),
        })
    }

    pub fn push_sticker(&self, sender_name: String, sticker: DecodedSticker) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.settings.enabled {
            return;
        }
        let dur = Duration::from_millis(inner.settings.duration_ms.clamp(800, 15_000));
        let frames_data: Vec<String> = sticker.frames.iter().filter_map(frame_data_url).collect();
        let delays_ms: Vec<u32> = sticker.frames.iter().map(|f| f.delay_ms.max(20)).collect();
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1).max(1);
        inner.toasts.push(StickerToast {
            id,
            sender_name,
            sticker,
            frames_data,
            delays_ms,
            shown_at: Instant::now(),
            duration: dur,
        });
        while inner.toasts.len() > 3 {
            inner.toasts.remove(0);
        }
        inner.revision = inner.revision.wrapping_add(1);
        self.wakeup.notify_all();
    }

    /// Queue a streamer-chat-style text bubble for incoming chat messages.
    pub fn push_chat(&self, sender_name: String, text: String) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.settings.enabled {
            return;
        }
        // Chat needs a minimum readability window regardless of sticker fade.
        let dur = Duration::from_millis(inner.settings.duration_ms.clamp(800, 15_000).max(2_800));
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1).max(1);
        inner.chats.push(ChatToast {
            id,
            sender_name,
            text,
            shown_at: Instant::now(),
            duration: dur,
        });
        while inner.chats.len() > 5 {
            inner.chats.remove(0);
        }
        inner.revision = inner.revision.wrapping_add(1);
        self.wakeup.notify_all();
    }

    /// Current toasts as plain data for the overlay window (also drives the
    /// native Wayland backend indirectly via the shared queues).
    pub fn view(&self) -> OverlayView {
        let inner = self.inner.lock().unwrap();
        let now = Instant::now();
        let corner = match inner.settings.corner {
            OverlayCorner::TopRight => "top-right",
            OverlayCorner::TopLeft => "top-left",
            OverlayCorner::BottomRight => "bottom-right",
            OverlayCorner::BottomLeft => "bottom-left",
        }
        .to_string();
        OverlayView {
            enabled: inner.settings.enabled,
            corner,
            size: inner.settings.size,
            margin: inner.settings.margin,
            chats: inner
                .chats
                .iter()
                .filter(|c| !c.is_expired(now))
                .map(|c| OverlayChatView {
                    id: c.id,
                    sender: c.sender_name.clone(),
                    text: c.text.clone(),
                    remaining_ms: c.remaining_ms(now),
                })
                .collect(),
            stickers: inner
                .toasts
                .iter()
                .filter(|t| !t.is_expired(now))
                .map(|t| OverlayStickerView {
                    id: t.id,
                    sender: t.sender_name.clone(),
                    frames: t.frames_data.clone(),
                    delays_ms: t.delays_ms.clone(),
                    remaining_ms: t.duration.saturating_sub(now.duration_since(t.shown_at)).as_millis() as u64,
                })
                .collect(),
        }
    }

    pub fn update_settings(&self, settings: OverlaySettings) {
        let mut inner = self.inner.lock().unwrap();
        inner.settings = settings;
        inner.revision = inner.revision.wrapping_add(1);
        self.wakeup.notify_all();
    }

    pub fn prune_expired(&self) -> bool {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        let before = inner.toasts.len() + inner.chats.len();
        inner.toasts.retain(|t| !t.is_expired(now));
        inner.chats.retain(|c| !c.is_expired(now));
        let changed = inner.toasts.len() + inner.chats.len() != before;
        if changed {
            inner.revision = inner.revision.wrapping_add(1);
        }
        !inner.toasts.is_empty() || !inner.chats.is_empty()
    }
}

pub fn start_overlay_backend(shared: Arc<OverlayShared>) {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            wayland::spawn_wayland_overlay(shared);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = shared;
    }
}
