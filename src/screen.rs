//! Screen sharing: capture (xcap), H.264 encode (openh264), fragment
//! fan-out over the mesh, and decode-to-JPEG for the webview on receive.
//!
//! Capture runs on its own thread (on Wayland a portal prompt may block
//! it, so it must never block the UI or audio threads). Receivers keep
//! only the newest complete frame per peer and drop anything that arrives
//! after a keyframe gap until the next IDR.

use crate::audio::OutboundAudio;
#[cfg(windows)]
use crate::codec::{ImaAdpcmState, FRAME_SAMPLES};
use crate::net::{NetCommand, ReceivedScreenFrame};
#[cfg(windows)]
use crate::protocol::AudioKind;
use crossbeam_channel::{Receiver, Sender};
use serde::Serialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct ScreenCaptureSettings {
    pub max_width: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

/// Latest decoded frame per sharer (key: peer addr, or "local" for ours),
/// shown by the UI. JPEGs are taken (drained) by the snapshot; the UI
/// keeps displaying the last one it received.
#[derive(Clone)]
pub struct StoredFrame {
    pub name: String,
    pub width: u16,
    pub height: u16,
    pub jpeg: Option<String>,
    pub updated: Instant,
}

pub type FrameStore = Arc<Mutex<HashMap<String, StoredFrame>>>;

pub fn new_frame_store() -> FrameStore {
    Arc::new(Mutex::new(HashMap::new()))
}

pub fn store_frame(
    store: &FrameStore,
    key: &str,
    name: &str,
    width: u16,
    height: u16,
    jpeg: Option<String>,
) {
    let mut map = store.lock().unwrap();
    let entry = map.entry(key.to_string()).or_insert_with(|| StoredFrame {
        name: name.to_string(),
        width,
        height,
        jpeg: None,
        updated: Instant::now(),
    });
    entry.name = name.to_string();
    entry.width = width;
    entry.height = height;
    if jpeg.is_some() {
        entry.jpeg = jpeg;
    }
    entry.updated = Instant::now();
}

pub fn store_remove(store: &FrameStore, key: &str) {
    store.lock().unwrap().remove(key);
}

/// One pickable capture source offered to the UI: a whole monitor or a
/// single window. `id` is the wire/config form: "monitor:<index>" or
/// "window:<window-id>".
#[derive(Clone, Debug, Serialize)]
pub struct CaptureSourceInfo {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub detail: String,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureTarget {
    Primary,
    Monitor(usize),
    Window(u32),
    /// Wayland: ask xdg-desktop-portal to show its own window/screen picker.
    Portal,
}

pub fn parse_capture_target(source: Option<&str>) -> CaptureTarget {
    match source {
        Some(s) if s.starts_with("monitor:") => s["monitor:".len()..]
            .parse::<usize>()
            .map(CaptureTarget::Monitor)
            .unwrap_or(CaptureTarget::Primary),
        Some(s) if s.starts_with("window:") => s["window:".len()..]
            .parse::<u32>()
            .map(CaptureTarget::Window)
            .unwrap_or(CaptureTarget::Primary),
        Some(s) if s.starts_with("portal:") => CaptureTarget::Portal,
        _ => CaptureTarget::Primary,
    }
}

/// Are we running in a Wayland session? Under Wayland xcap's window capture
/// uses X11 (so native Wayland windows are invisible and XWayland ones often
/// come back black) and its monitor capture takes a one-off portal screenshot
/// per frame. That is why screen sharing has to go through the ScreenCast
/// portal + PipeWire instead, exactly like Discord does.
#[cfg(target_os = "linux")]
pub fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE")
            .map(|v| v.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

/// Enumerate everything the user could share. On X11/Windows that means
/// monitors first (primary flagged), then windows in z-order. On Wayland the
/// compositor owns capture, so the only entry is the portal picker.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn list_capture_sources() -> Vec<CaptureSourceInfo> {
    // Wayland has no reliable in-process window enumeration/capture API. Both
    // specific-window and full-screen sharing must be authorised by the
    // compositor through xdg-desktop-portal, so offer its picker as a source.
    #[cfg(target_os = "linux")]
    if is_wayland_session() {
        return vec![CaptureSourceInfo {
            id: "portal:any".into(),
            kind: "portal".into(),
            label: "Window or screen…".into(),
            detail: "Pick a specific window or an entire display in the system dialog"
                .into(),
            width: 0,
            height: 0,
            minimized: false,
        }];
    }
    let mut out = Vec::new();
    if let Ok(monitors) = xcap::Monitor::all() {
        for (i, m) in monitors.iter().enumerate() {
            let w = m.width().unwrap_or(0);
            let h = m.height().unwrap_or(0);
            let name = m.name().unwrap_or_default();
            let primary = m.is_primary().unwrap_or(false);
            let label = if !name.trim().is_empty() {
                name.trim().to_string()
            } else {
                format!("Display {}", i + 1)
            };
            out.push(CaptureSourceInfo {
                id: format!("monitor:{i}"),
                kind: "monitor".into(),
                label,
                detail: format!(
                    "Entire screen · {w}×{h}{}",
                    if primary { " · main display" } else { "" }
                ),
                width: w,
                height: h,
                minimized: false,
            });
        }
    }
    if let Ok(windows) = xcap::Window::all() {
        for w in &windows {
            let width = w.width().unwrap_or(0);
            let height = w.height().unwrap_or(0);
            if width < 160 || height < 120 {
                continue;
            }
            let Ok(id) = w.id() else { continue };
            if id == 0 {
                continue;
            }
            let title = w.title().unwrap_or_default();
            let app = w.app_name().unwrap_or_default();
            let label = if !title.trim().is_empty() {
                title.trim().to_string()
            } else if !app.trim().is_empty() {
                app.trim().to_string()
            } else {
                format!("Window {id}")
            };
            let minimized = w.is_minimized().unwrap_or(false);
            out.push(CaptureSourceInfo {
                id: format!("window:{id}"),
                kind: "window".into(),
                label,
                detail: format!(
                    "{}{width}×{height}{}",
                    if app.trim().is_empty() {
                        String::new()
                    } else {
                        format!("{} · ", app.trim())
                    },
                    if minimized { " · minimized" } else { "" }
                ),
                width,
                height,
                minimized,
            });
        }
    }
    out
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn list_capture_sources() -> Vec<CaptureSourceInfo> {
    Vec::new()
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn find_window(id: u32) -> Option<xcap::Window> {
    xcap::Window::all()
        .ok()?
        .into_iter()
        .find(|w| w.id().unwrap_or(0) == id)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn primary_monitor() -> Option<xcap::Monitor> {
    let monitors = xcap::Monitor::all().ok()?;
    let idx = monitors
        .iter()
        .position(|m| m.is_primary().unwrap_or(false))
        .unwrap_or(0);
    monitors.into_iter().nth(idx)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
enum LiveSource {
    Monitor(xcap::Monitor),
    Window(xcap::Window),
    /// Wayland only: a persistent PipeWire stream authorised by the
    /// xdg-desktop-portal ScreenCast picker.
    #[cfg(target_os = "linux")]
    Portal {
        recorder: xcap::VideoRecorder,
        rx: xcap::FrameReceiver,
    },
}

/// Convert an xcap frame to an RGBA image. xcap's PipeWire reader copies the
/// negotiated buffer chunk verbatim, so some compositors hand us rows padded
/// to a stride larger than `width * 4`; repack those to tightly packed RGBA.
#[cfg(target_os = "linux")]
fn frame_to_rgba(frame: xcap::Frame) -> Result<image::RgbaImage, String> {
    let (width, height) = (frame.width, frame.height);
    if width == 0 || height == 0 {
        return Err("The screen-share stream returned an empty frame".into());
    }
    let row_bytes = width as usize * 4;
    let expected = row_bytes * height as usize;
    if frame.raw.len() < expected {
        return Err("The screen-share stream returned a truncated frame".into());
    }
    let raw = if frame.raw.len() == expected {
        frame.raw
    } else {
        let len = frame.raw.len();
        if len % height as usize != 0 {
            return Err("The screen-share stream returned a malformed frame".into());
        }
        let stride = len / height as usize;
        if stride < row_bytes {
            return Err("The screen-share stream returned a malformed frame".into());
        }
        let mut packed = Vec::with_capacity(expected);
        for row in frame.raw.chunks_exact(stride) {
            packed.extend_from_slice(&row[..row_bytes]);
        }
        packed
    };
    image::RgbaImage::from_raw(width, height, raw)
        .ok_or_else(|| "The screen-share stream returned an invalid frame".to_string())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl LiveSource {
    /// Next frame from the source. `Ok(None)` means "nothing yet, check the
    /// stop flag and call again" (used by the PipeWire portal path, which is
    /// damage-driven and may not produce a frame while the screen is static).
    fn next_frame(&mut self, stop: &AtomicBool) -> Result<Option<image::RgbaImage>, String> {
        match self {
            LiveSource::Monitor(m) => m
                .capture_image()
                .map(Some)
                .map_err(|e| format!("{e:?}")),
            LiveSource::Window(w) => w
                .capture_image()
                .map(Some)
                .map_err(|e| format!("{e:?}")),
            #[cfg(target_os = "linux")]
            LiveSource::Portal { rx, .. } => loop {
                if stop.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(mut frame) => {
                        // The portal stream can be faster than our encoder;
                        // drop intermediate frames so we never build a lag.
                        while let Ok(next) = rx.try_recv() {
                            frame = next;
                        }
                        return frame_to_rgba(frame).map(Some);
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("The screen-sharing stream ended".into())
                    }
                }
            },
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl Drop for LiveSource {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let LiveSource::Portal { recorder, .. } = self {
            let _ = recorder.stop();
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn window_label(w: &xcap::Window) -> String {
    let title = w.title().unwrap_or_default();
    if !title.trim().is_empty() {
        return title.trim().to_string();
    }
    let app = w.app_name().unwrap_or_default();
    if !app.trim().is_empty() {
        return app.trim().to_string();
    }
    "selected window".to_string()
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn monitor_label(m: &xcap::Monitor, index: usize) -> String {
    let name = m.name().unwrap_or_default();
    if name.trim().is_empty() {
        format!("Display {}", index + 1)
    } else {
        name.trim().to_string()
    }
}

/// Resolve a target to a live source + display label. Falls back to the
/// primary monitor (with a status note) when the picked window is gone.
/// Wayland capture always goes through xdg-desktop-portal's ScreenCast
/// picker. That is what lets the user choose a *specific window* (including
/// native Wayland windows) the same way Discord's share dialog does.
#[cfg(target_os = "linux")]
fn resolve_wayland_source(status_tx: &Sender<String>) -> Option<(LiveSource, String)> {
    let _ = status_tx.try_send(
        "Choose the window or screen to share in the system dialog…".into(),
    );
    let monitors = match xcap::Monitor::all() {
        Ok(m) if !m.is_empty() => m,
        Ok(_) => {
            let _ = status_tx.try_send(
                "No displays were reported by the compositor for the screen-cast portal."
                    .into(),
            );
            return None;
        }
        Err(e) => {
            let _ = status_tx.try_send(format!(
                "Could not reach the display server for screen sharing ({e:?})."
            ));
            return None;
        }
    };
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .cloned()
        .or_else(|| monitors.into_iter().next())?;
    match monitor.video_recorder() {
        Ok((recorder, rx)) => {
            if let Err(e) = recorder.start() {
                let _ = status_tx.try_send(format!("Screen capture could not start: {e:?}"));
                return None;
            }
            Some((LiveSource::Portal { recorder, rx }, "window or screen".into()))
        }
        Err(e) => {
            let _ = status_tx.try_send(format!(
                "The Wayland screen picker failed ({e:?}). Make sure xdg-desktop-portal \
                 and PipeWire are installed and running."
            ));
            None
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn resolve_source(
    target: &CaptureTarget,
    status_tx: &Sender<String>,
) -> Option<(LiveSource, String)> {
    #[cfg(target_os = "linux")]
    if is_wayland_session() {
        let _ = target;
        return resolve_wayland_source(status_tx);
    }
    match target {
        CaptureTarget::Window(id) => match find_window(*id) {
            Some(w) => {
                let label = window_label(&w);
                Some((LiveSource::Window(w), label))
            }
            None => {
                let _ = status_tx.try_send(
                    "That window is no longer available — sharing your main display instead."
                        .into(),
                );
                primary_monitor().map(|m| { let label = monitor_label(&m, 0); (LiveSource::Monitor(m), label) })
            }
        },
        CaptureTarget::Monitor(idx) => {
            let monitors = xcap::Monitor::all().ok()?;
            let chosen = monitors.into_iter().nth(*idx);
            match chosen {
                Some(m) => {
                    let label = monitor_label(&m, *idx);
                    Some((LiveSource::Monitor(m), label))
                }
                None => primary_monitor().map(|m| { let label = monitor_label(&m, 0); (LiveSource::Monitor(m), label) }),
            }
        }
        CaptureTarget::Primary | CaptureTarget::Portal => {
            primary_monitor().map(|m| { let label = monitor_label(&m, 0); (LiveSource::Monitor(m), label) })
        }
    }
}

/// Sentinel status message telling the app core "the capture thread for
/// generation `gen` ended unexpectedly" so it can clear the session and
/// tell peers sharing stopped.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn send_capture_ended(status_tx: &Sender<String>, gen: u64, msg: String) {
    let _ = status_tx.try_send(format!("\u{1}screen-ended:{gen}:{msg}"));
}

pub struct ScreenSession {
    pub gen: u64,
    stop: Arc<AtomicBool>,
    #[allow(dead_code)]
    video_thread: Option<JoinHandle<()>>,
    #[cfg(target_os = "linux")]
    pw_audio: Option<crate::audio_pipewire::SystemAudioSession>,
    #[cfg(windows)]
    #[allow(dead_code)]
    audio_thread: Option<JoinHandle<()>>,
}

impl ScreenSession {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        #[cfg(target_os = "linux")]
        if let Some(mut session) = self.pw_audio.take() {
            session.stop();
        }
        // The capture thread is deliberately not joined: on Wayland it can
        // be parked inside a portal call and joining would hang the UI.
        // It checks the stop flag after its current frame and exits.
        self.video_thread = None;
        #[cfg(windows)]
        {
            self.audio_thread = None;
        }
    }
}

impl Drop for ScreenSession {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn jpeg_data_url(img: &image::DynamicImage, quality: u8) -> Option<String> {
    let mut buf = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    encoder.encode_image(img).ok()?;
    Some(format!("data:image/jpeg;base64,{}", base64_encode(&buf)))
}

/// Convert even-sized RGBA8 to packed YUV420 (Y plane, then U, then V),
/// BT.601 limited range — the layout openh264's `YUVBuffer::from_vec`
/// expects.
pub fn rgba_to_yuv420(rgba: &[u8], width: usize, height: usize) -> Vec<u8> {
    fn px(rgba: &[u8], w: usize, x: usize, y: usize) -> (i32, i32, i32) {
        let i = (y * w + x) * 4;
        (
            rgba[i] as i32,
            rgba[i + 1] as i32,
            rgba[i + 2] as i32,
        )
    }
    fn y_of(r: i32, g: i32, b: i32) -> u8 {
        (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8
    }
    fn u_of(r: i32, g: i32, b: i32) -> u8 {
        (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8
    }
    fn v_of(r: i32, g: i32, b: i32) -> u8 {
        (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8
    }
    let y_len = width * height;
    let mut out = vec![0u8; y_len * 3 / 2];
    for y in 0..height {
        for x in 0..width {
            let (r, g, b) = px(rgba, width, x, y);
            out[y * width + x] = y_of(r, g, b);
        }
    }
    let cw = width / 2;
    for cy in 0..height / 2 {
        for cx in 0..cw {
            let x = cx * 2;
            let y = cy * 2;
            let x2 = (x + 1).min(width - 1);
            let y2 = (y + 1).min(height - 1);
            let mut sr = 0;
            let mut sg = 0;
            let mut sb = 0;
            for &(qx, qy) in &[(x, y), (x2, y), (x, y2), (x2, y2)] {
                let (r, g, b) = px(rgba, width, qx, qy);
                sr += r;
                sg += g;
                sb += b;
            }
            let (r, g, b) = (sr / 4, sg / 4, sb / 4);
            let idx = y_len + cy * cw + cx;
            out[idx] = u_of(r, g, b);
            out[idx + cw * (height / 2)] = v_of(r, g, b);
        }
    }
    out
}

pub fn even_scaled_dims(w: u32, h: u32, max_width: u32) -> (u32, u32) {
    let max_width = max_width.max(160);
    let (mut tw, mut th) = (w, h);
    if tw > max_width {
        th = (h.saturating_mul(max_width) + w.max(1) / 2) / w.max(1);
        tw = max_width;
    }
    let even = |v: u32| (v.max(2) & !1).max(2);
    (even(tw), even(th))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn make_encoder(
    width: usize,
    height: usize,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<openh264::encoder::Encoder, String> {
    use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate};
    use openh264::OpenH264API;
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(bitrate_kbps.saturating_mul(1000)))
        .max_frame_rate(FrameRate::from_hz(fps.max(1) as f32));
    Encoder::with_api_config(OpenH264API::from_source(), config)
        .map_err(|e| format!("H.264 encoder init failed ({width}x{height}): {e:?}"))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn assemble_access_unit(bs: &openh264::encoder::EncodedBitStream) -> Vec<u8> {
    let mut au = Vec::new();
    for l in 0..bs.num_layers() {
        let Some(layer) = bs.layer(l) else { continue };
        for n in 0..layer.nal_count() {
            let Some(nal) = layer.nal_unit(n) else { continue };
            let has_start = nal.starts_with(&[0, 0, 1]) || nal.starts_with(&[0, 0, 0, 1]);
            if !has_start {
                au.extend_from_slice(&[0, 0, 0, 1]);
            }
            au.extend_from_slice(nal);
        }
    }
    au
}

#[allow(clippy::too_many_arguments)]
pub fn start_screen_capture(
    net_cmd: Sender<NetCommand>,
    audio_net: Sender<OutboundAudio>,
    settings: ScreenCaptureSettings,
    store: FrameStore,
    status_tx: Sender<String>,
    with_video: bool,
    with_audio: bool,
    source: Option<String>,
    gen: u64,
) -> Result<ScreenSession, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut session = ScreenSession {
        gen,
        stop: Arc::clone(&stop),
        video_thread: None,
        #[cfg(target_os = "linux")]
        pw_audio: None,
        #[cfg(windows)]
        audio_thread: None,
    };

    if with_video {
        let stop_c = Arc::clone(&stop);
        let net_c = net_cmd.clone();
        let store_c = Arc::clone(&store);
        let status_c = status_tx.clone();
        let handle = std::thread::Builder::new()
            .name("screen-capture".into())
            .spawn(move || {
                capture_loop(net_c, store_c, status_c, stop_c, settings, source, gen);
            })
            .map_err(|e| format!("Failed to spawn capture thread: {e}"))?;
        session.video_thread = Some(handle);
    }
    if with_audio {
        start_system_audio(&mut session, audio_net, status_tx);
    }
    Ok(session)
}

fn start_system_audio(
    session: &mut ScreenSession,
    audio_net: Sender<OutboundAudio>,
    status_tx: Sender<String>,
) {
    #[cfg(target_os = "linux")]
    {
        match crate::audio_pipewire::start_system_audio_capture(audio_net) {
            Ok(pw) => session.pw_audio = Some(pw),
            Err(e) => {
                let _ = status_tx.try_send(format!("System audio: {e}"));
            }
        }
    }
    #[cfg(windows)]
    {
        let stop_c = Arc::clone(&session.stop);
        let status_c = status_tx.clone();
        match std::thread::Builder::new()
            .name("screen-audio-win".into())
            .spawn(move || windows_system_audio(stop_c, audio_net, status_c))
        {
            Ok(h) => session.audio_thread = Some(h),
            Err(e) => {
                let _ = status_tx.try_send(format!("System audio: {e}"));
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = audio_net;
        let _ = status_tx.try_send(
            "System audio capture is not supported on this platform yet".into(),
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
fn capture_loop(
    net_cmd: Sender<NetCommand>,
    store: FrameStore,
    status_tx: Sender<String>,
    stop: Arc<AtomicBool>,
    settings: ScreenCaptureSettings,
    source: Option<String>,
    gen: u64,
) {
    use openh264::formats::YUVBuffer;

    let target = parse_capture_target(source.as_deref());
    let (mut live, label) = match resolve_source(&target, &status_tx) {
        Some(pair) => pair,
        None => {
            send_capture_ended(
                &status_tx,
                gen,
                "Screen capture did not start".into(),
            );
            return;
        }
    };
    let mut preview_name = format!("You · {}", label);
    if preview_name.chars().count() > 48 {
        preview_name = preview_name.chars().take(48).collect();
    }

    let fps = settings.fps.clamp(1, 60);
    let interval = Duration::from_millis(1000 / fps as u64);
    let keyframe_every = (fps * 2).max(1);
    let preview_every = (fps / 10).max(1);
    let mut encoder = None;
    let mut encoder_dims: Option<(usize, usize)> = None;
    let mut refreshes_since_success = 0u32;
    let mut frames_since_key = u32::MAX;
    let mut frame_no: u64 = 0;
    let mut fails = 0u32;
    let mut announced_dims: Option<(u16, u16)> = None;

    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        let img = match live.next_frame(&stop) {
            Ok(Some(i)) => {
                fails = 0;
                refreshes_since_success = 0;
                i
            }
            Ok(None) => break,
            Err(e) => {
                // Window sharing: the window may have been closed (stop
                // cleanly) or its handle went stale (re-resolve it).
                if let CaptureTarget::Window(id) = target {
                    refreshes_since_success += 1;
                    match find_window(id) {
                        Some(fresh) => {
                            if refreshes_since_success > 10 {
                                send_capture_ended(
                                    &status_tx,
                                    gen,
                                    format!(
                                        "Capturing that window stopped working ({e}). Full-screen sharing may work better on this system."
                                    ),
                                );
                                return;
                            }
                            live = LiveSource::Window(fresh);
                            std::thread::sleep(Duration::from_millis(200));
                            continue;
                        }
                        None => {
                            send_capture_ended(
                                &status_tx,
                                gen,
                                "The shared window was closed — screen sharing stopped."
                                    .into(),
                            );
                            return;
                        }
                    }
                }
                fails += 1;
                if fails >= 5 {
                    send_capture_ended(
                        &status_tx,
                        gen,
                        format!("Screen capture stopped working: {e}"),
                    );
                    return;
                }
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let (sw, sh) = (img.width(), img.height());
        let (tw, th) = even_scaled_dims(sw, sh, settings.max_width);
        let resized = if tw == sw && th == sh {
            img
        } else {
            image::imageops::resize(&img, tw, th, image::imageops::FilterType::Triangle)
        };
        let (w16, h16) = (tw as u16, th as u16);
        if announced_dims != Some((w16, h16)) {
            announced_dims = Some((w16, h16));
            let _ = net_cmd.send(NetCommand::SetScreenState {
                sharing: true,
                video: true,
                width: w16,
                height: h16,
            });
        }

        let dims_changed = encoder_dims != Some((tw as usize, th as usize));
        if encoder.is_none() || dims_changed || frames_since_key >= keyframe_every {
            match make_encoder(tw as usize, th as usize, fps, settings.bitrate_kbps) {
                Ok(enc) => {
                    encoder = Some(enc);
                    encoder_dims = Some((tw as usize, th as usize));
                    frames_since_key = 0;
                }
                Err(e) => {
                    send_capture_ended(&status_tx, gen, e);
                    return;
                }
            }
        }
        let yuv = YUVBuffer::from_vec(
            rgba_to_yuv420(resized.as_raw(), tw as usize, th as usize),
            tw as usize,
            th as usize,
        );
        let au = {
            let enc = encoder.as_mut().expect("encoder ready");
            match enc.encode(&yuv) {
                Ok(bs) => assemble_access_unit(&bs),
                Err(e) => {
                    let _ = status_tx.try_send(format!("Video encode failed: {e:?}"));
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
        };
        let keyframe = frames_since_key == 0;
        frames_since_key += 1;
        if net_cmd
            .send(NetCommand::ScreenShareFrame {
                au,
                width: w16,
                height: h16,
                keyframe,
            })
            .is_err()
        {
            return;
        }

        if frame_no % preview_every as u64 == 0 {
            let dyn_img = image::DynamicImage::ImageRgba8(resized.clone());
            if let Some(url) = jpeg_data_url(&dyn_img, 62) {
                store_frame(&store, "local", &preview_name, w16, h16, Some(url));
            }
        }
        frame_no += 1;

        let elapsed = started.elapsed();
        if elapsed < interval {
            std::thread::sleep(interval - elapsed);
        }
    }
}

#[cfg(windows)]
fn windows_system_audio(
    stop: Arc<AtomicBool>,
    tx: Sender<OutboundAudio>,
    status_tx: Sender<String>,
) {
    use std::collections::VecDeque;
    use wasapi::*;
    let fail = |status_tx: &Sender<String>, msg: String| {
        let _ = status_tx.try_send(msg);
    };
    let _ = initialize_mta();
    let enumerator = match DeviceEnumerator::new() {
        Ok(e) => e,
        Err(e) => {
            fail(&status_tx, format!("System audio: {e:?}"));
            return;
        }
    };
    let device = match enumerator.get_default_device(Direction::Render) {
        Ok(d) => d,
        Err(e) => {
            fail(&status_tx, format!("System audio: {e:?}"));
            return;
        }
    };
    let mut client = match device.get_iaudioclient() {
        Ok(c) => c,
        Err(e) => {
            fail(&status_tx, format!("System audio: {e:?}"));
            return;
        }
    };
    // 48 kHz float stereo; WASAPI autoconverts the render endpoint mix.
    let desired_format = WaveFormat::new(32, 32, SampleType::Float, 48000, 2, None);
    let mode = StreamMode::PollingShared {
        autoconvert: true,
        buffer_duration_hns: 0,
    };
    if let Err(e) = client.initialize_client(&desired_format, Direction::Capture, mode, None) {
        fail(&status_tx, format!("System audio: {e:?}"));
        return;
    }
    let capture = match client.get_audiocaptureclient() {
        Ok(c) => c,
        Err(e) => {
            fail(&status_tx, format!("System audio: {e:?}"));
            return;
        }
    };
    if let Err(e) = client.start_stream() {
        fail(&status_tx, format!("System audio: {e:?}"));
        return;
    }
    let mut deque: VecDeque<u8> = VecDeque::new();
    let mut frame_buf: Vec<f32> = Vec::with_capacity(FRAME_SAMPLES);
    let mut adpcm = ImaAdpcmState::default();
    let mut seq: u32 = 0;
    let mut bytes: Vec<u8> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        match capture.read_from_device_to_deque(&mut deque) {
            Ok(_) => {}
            Err(e) => {
                fail(&status_tx, format!("System audio: {e:?}"));
                return;
            }
        }
        if deque.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        bytes.clear();
        bytes.extend(deque.drain(..));
        for pair in bytes.chunks_exact(8) {
            let l = f32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]);
            let r = f32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]);
            frame_buf.push(((l + r) * 0.5).clamp(-1.0, 1.0));
            if frame_buf.len() >= FRAME_SAMPLES {
                let encoded = adpcm.encode_frame(&frame_buf);
                seq = seq.wrapping_add(1);
                let _ = tx.try_send(OutboundAudio {
                    kind: AudioKind::Screen,
                    seq,
                    adpcm: encoded,
                });
                frame_buf.clear();
            }
        }
    }
}

/// Decode completed access units to JPEGs for the webview, on its own
/// thread so the mesh loop never stalls on a frame.
pub fn spawn_screen_decoder(rx: Receiver<ReceivedScreenFrame>, store: FrameStore) {
    std::thread::Builder::new()
        .name("screen-decode".into())
        .spawn(move || {
            use openh264::decoder::Decoder;
            use openh264::formats::YUVSource;
            let mut decoders: HashMap<SocketAddr, Decoder> = HashMap::new();
            let mut hungry: std::collections::HashSet<SocketAddr> =
                std::collections::HashSet::new();
            while let Ok(frame) = rx.recv() {
                let addr = frame.addr;
                if !frame.keyframe && hungry.contains(&addr) {
                    continue;
                }
                let dec = decoders
                    .entry(addr)
                    .or_insert_with(|| Decoder::new().expect("decoder"));
                let mut latest: Option<Vec<u8>> = None;
                let mut failed = false;
                for packet in openh264::nal_units(&frame.au) {
                    match dec.decode(packet) {
                        Ok(Some(yuv)) => {
                            let mut rgb = vec![0u8; yuv.rgb8_len()];
                            yuv.write_rgb8(&mut rgb);
                            latest = Some(rgb);
                        }
                        Ok(None) => {}
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    hungry.insert(addr);
                    if let Ok(fresh) = Decoder::new() {
                        decoders.insert(addr, fresh);
                    }
                    continue;
                }
                hungry.remove(&addr);
                if let Some(rgb) = latest {
                    if frame.width >= 2 && frame.height >= 2 {
                        let img = image::DynamicImage::ImageRgb8(
                            image::RgbImage::from_raw(frame.width as u32, frame.height as u32, rgb)
                                .unwrap_or_else(|| {
                                    image::RgbImage::new(frame.width as u32, frame.height as u32)
                                }),
                        );
                        if let Some(url) = jpeg_data_url(&img, 70) {
                            store_frame(
                                &store,
                                &addr.to_string(),
                                &frame.sender_name,
                                frame.width,
                                frame.height,
                                Some(url),
                            );
                        }
                    }
                }
            }
        })
        .expect("spawn screen-decode");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_frames_with_padded_rows_are_repacked() {
        // 2x2 RGBA with a 12-byte stride (4 bytes of padding per row).
        let row = [1u8, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0];
        let mut raw = Vec::new();
        raw.extend_from_slice(&row);
        raw.extend_from_slice(&row);
        let img = frame_to_rgba(xcap::Frame::new(2, 2, raw)).unwrap();
        assert_eq!(img.dimensions(), (2, 2));
        assert_eq!(img.as_raw().len(), 2 * 2 * 4);
        assert_eq!(&img.as_raw()[..4], &[1, 2, 3, 4]);
        assert_eq!(&img.as_raw()[4..8], &[5, 6, 7, 8]);
        assert_eq!(&img.as_raw()[8..12], &[1, 2, 3, 4]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_frames_reject_truncated_buffers() {
        let err = frame_to_rgba(xcap::Frame::new(4, 4, vec![0; 10])).unwrap_err();
        assert!(err.contains("truncated"), "{err}");
    }

    #[test]
    fn yuv_conversion_of_solid_red() {
        let (w, h) = (4usize, 2usize);
        let mut rgba = vec![0u8; w * h * 4];
        for px in rgba.chunks_exact_mut(4) {
            px[0] = 255;
            px[3] = 255;
        }
        let yuv = rgba_to_yuv420(&rgba, w, h);
        assert_eq!(yuv.len(), w * h * 3 / 2);
        // BT.601 limited: pure red -> Y~82, U~90, V~240.
        assert!((yuv[0] as i32 - 82).abs() <= 2, "Y={}", yuv[0]);
        let u = yuv[w * h];
        let v = yuv[w * h + w / 2];
        assert!((u as i32 - 90).abs() <= 3, "U={u}");
        assert!((v as i32 - 240).abs() <= 3, "V={v}");
    }

    #[test]
    fn scaled_dims_stay_even() {
        assert_eq!(even_scaled_dims(2560, 1440, 1280), (1280, 720));
        assert_eq!(even_scaled_dims(1366, 768, 1280), (1280, 720));
        assert_eq!(even_scaled_dims(800, 600, 1280), (800, 600));
        assert_eq!(even_scaled_dims(801, 601, 1280), (800, 600));
    }

    #[test]
    fn parse_capture_targets() {
        assert_eq!(parse_capture_target(None), CaptureTarget::Primary);
        assert_eq!(parse_capture_target(Some("")), CaptureTarget::Primary);
        assert_eq!(
            parse_capture_target(Some("monitor:0")),
            CaptureTarget::Monitor(0)
        );
        assert_eq!(
            parse_capture_target(Some("monitor:2")),
            CaptureTarget::Monitor(2)
        );
        assert_eq!(
            parse_capture_target(Some("window:12345")),
            CaptureTarget::Window(12345)
        );
        assert_eq!(
            parse_capture_target(Some("portal:any")),
            CaptureTarget::Portal
        );
        assert_eq!(
            parse_capture_target(Some("monitor:abc")),
            CaptureTarget::Primary
        );
        assert_eq!(
            parse_capture_target(Some("banana")),
            CaptureTarget::Primary
        );
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn h264_roundtrip() {
        use openh264::decoder::Decoder;
        use openh264::formats::{YUVBuffer, YUVSource};
        let (w, h) = (64usize, 48usize);
        let mut rgba = vec![0u8; w * h * 4];
        for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
            px[0] = if i % 2 == 0 { 200 } else { 40 };
            px[1] = 90;
            px[2] = 140;
            px[3] = 255;
        }
        let yuv = YUVBuffer::from_vec(rgba_to_yuv420(&rgba, w, h), w, h);
        let mut enc = make_encoder(w, h, 30, 500).unwrap();
        let bs = enc.encode(&yuv).unwrap();
        let au = assemble_access_unit(&bs);
        assert!(!au.is_empty());
        let mut dec = Decoder::new().unwrap();
        let mut got = None;
        for packet in openh264::nal_units(&au) {
            if let Ok(Some(y)) = dec.decode(packet) {
                let mut rgb = vec![0u8; y.rgb8_len()];
                y.write_rgb8(&mut rgb);
                got = Some(rgb);
            }
        }
        let rgb = got.expect("decoded a frame");
        assert_eq!(rgb.len(), w * h * 3);
        // first pixel roughly red-dominant (200,90,140) within encoder slop
        assert!(rgb[0] > rgb[1] && rgb[0] > 120, "rgb0={:?}", &rgb[..3]);
    }
}
