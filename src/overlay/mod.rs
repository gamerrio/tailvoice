#[cfg(target_os = "linux")]
pub mod wayland;
pub mod viewport;

use crate::config::OverlayCorner;
use crate::media::{DecodedFrame, DecodedSticker};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct StickerToast {
    pub sender_name: String,
    pub sticker: DecodedSticker,
    pub shown_at: Instant,
    pub duration: Duration,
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
    pub settings: OverlaySettings,
    pub wayland_active: bool,
    pub wayland_error: Option<String>,
    pub revision: u64,
}

impl OverlayShared {
    pub fn new(settings: OverlaySettings) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(OverlayInner {
                toasts: Vec::new(),
                settings,
                wayland_active: false,
                wayland_error: None,
                revision: 0,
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
        inner.toasts.push(StickerToast {
            sender_name,
            sticker,
            shown_at: Instant::now(),
            duration: dur,
        });
        while inner.toasts.len() > 3 {
            inner.toasts.remove(0);
        }
        inner.revision = inner.revision.wrapping_add(1);
        self.wakeup.notify_all();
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
        let before = inner.toasts.len();
        inner.toasts.retain(|t| !t.is_expired(now));
        let changed = inner.toasts.len() != before;
        if changed {
            inner.revision = inner.revision.wrapping_add(1);
        }
        !inner.toasts.is_empty()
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
