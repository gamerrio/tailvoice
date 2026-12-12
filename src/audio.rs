use crate::codec::{decode_adpcm_frame, ImaAdpcmState, FRAME_SAMPLES, TARGET_SAMPLE_RATE};
use crate::protocol::AudioKind;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use crossbeam_channel::Sender;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_VOICE_QUEUE_SAMPLES: usize = FRAME_SAMPLES * 8; // 160 ms
const MAX_SOUNDBOARD_QUEUE_SAMPLES: usize = FRAME_SAMPLES * 12; // 240 ms
const MAX_LOCAL_SB_QUEUE_SAMPLES: usize = FRAME_SAMPLES * 10;

#[derive(Clone, Debug)]
pub struct OutboundAudio {
    pub kind: AudioKind,
    pub seq: u32,
    pub adpcm: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct AudioSettings {
    pub vad_threshold: f32,
    pub push_to_talk: bool,
    pub mic_gain: f32,
    pub master_voice_volume: f32,
    pub local_soundboard_volume: f32,
    pub remote_soundboard_volume: f32,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            vad_threshold: 0.02,
            push_to_talk: false,
            mic_gain: 1.0,
            master_voice_volume: 1.0,
            local_soundboard_volume: 0.65,
            remote_soundboard_volume: 0.85,
        }
    }
}

pub struct PeerAudioBuffer {
    pub voice_queue: VecDeque<f32>,
    pub sound_queue: VecDeque<f32>,
    pub voice_volume: f32,
    pub muted: bool,
    pub soundboard_muted: bool,
    pub last_voice_at: Option<Instant>,
    pub last_sound_at: Option<Instant>,
}

impl Default for PeerAudioBuffer {
    fn default() -> Self {
        Self {
            voice_queue: VecDeque::with_capacity(MAX_VOICE_QUEUE_SAMPLES),
            sound_queue: VecDeque::with_capacity(MAX_SOUNDBOARD_QUEUE_SAMPLES),
            voice_volume: 1.0,
            muted: false,
            soundboard_muted: false,
            last_voice_at: None,
            last_sound_at: None,
        }
    }
}

struct ActiveSoundClip {
    pcm: Arc<Vec<f32>>,
    cursor: usize,
}

pub struct AudioShared {
    pub muted: AtomicBool,
    pub deafened: AtomicBool,
    pub ptt_held: AtomicBool,
    pub mic_level_bits: AtomicU32,
    pub mic_transmitting: AtomicBool,
    pub settings: Mutex<AudioSettings>,
    pub peers: Mutex<HashMap<SocketAddr, PeerAudioBuffer>>,
    active_clips: Mutex<Vec<ActiveSoundClip>>,
    local_sb_queue: Mutex<VecDeque<f32>>,
}

impl AudioShared {
    pub fn new(settings: AudioSettings) -> Arc<Self> {
        Arc::new(Self {
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            ptt_held: AtomicBool::new(false),
            mic_level_bits: AtomicU32::new(0.0_f32.to_bits()),
            mic_transmitting: AtomicBool::new(false),
            settings: Mutex::new(settings),
            peers: Mutex::new(HashMap::new()),
            active_clips: Mutex::new(Vec::new()),
            local_sb_queue: Mutex::new(VecDeque::with_capacity(MAX_LOCAL_SB_QUEUE_SAMPLES)),
        })
    }

    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level_bits.load(Ordering::Relaxed))
    }

    pub fn play_sound_clip(&self, pcm: Arc<Vec<f32>>) {
        self.active_clips
            .lock()
            .unwrap()
            .push(ActiveSoundClip { pcm, cursor: 0 });
    }

    pub fn stop_all_sounds(&self) {
        self.active_clips.lock().unwrap().clear();
        self.local_sb_queue.lock().unwrap().clear();
    }

    pub fn active_sound_count(&self) -> usize {
        self.active_clips.lock().unwrap().len()
    }

    pub fn push_remote_audio(&self, addr: SocketAddr, kind: AudioKind, adpcm: &[u8]) {
        if self.deafened.load(Ordering::Relaxed) {
            return;
        }
        let Some(samples) = decode_adpcm_frame(adpcm) else {
            return;
        };
        let mut peers = self.peers.lock().unwrap();
        let entry = peers.entry(addr).or_default();
        match kind {
            AudioKind::Voice => {
                if entry.muted {
                    return;
                }
                for s in samples {
                    if entry.voice_queue.len() >= MAX_VOICE_QUEUE_SAMPLES {
                        entry.voice_queue.pop_front();
                    }
                    entry.voice_queue.push_back(s);
                }
                entry.last_voice_at = Some(Instant::now());
            }
            AudioKind::Soundboard => {
                if entry.soundboard_muted {
                    return;
                }
                for s in samples {
                    if entry.sound_queue.len() >= MAX_SOUNDBOARD_QUEUE_SAMPLES {
                        entry.sound_queue.pop_front();
                    }
                    entry.sound_queue.push_back(s);
                }
                entry.last_sound_at = Some(Instant::now());
            }
        }
    }

    pub fn set_peer_muted(&self, addr: SocketAddr, muted: bool) {
        let mut peers = self.peers.lock().unwrap();
        let entry = peers.entry(addr).or_default();
        entry.muted = muted;
        if muted {
            entry.voice_queue.clear();
        }
    }

    pub fn set_peer_soundboard_muted(&self, addr: SocketAddr, muted: bool) {
        let mut peers = self.peers.lock().unwrap();
        let entry = peers.entry(addr).or_default();
        entry.soundboard_muted = muted;
        if muted {
            entry.sound_queue.clear();
        }
    }

    pub fn set_peer_volume(&self, addr: SocketAddr, vol: f32) {
        let mut peers = self.peers.lock().unwrap();
        peers.entry(addr).or_default().voice_volume = vol.clamp(0.0, 2.0);
    }

    pub fn is_peer_speaking(&self, addr: &SocketAddr) -> bool {
        let peers = self.peers.lock().unwrap();
        peers
            .get(addr)
            .and_then(|p| p.last_voice_at)
            .map(|t| t.elapsed() < Duration::from_millis(260))
            .unwrap_or(false)
    }

    pub fn is_peer_soundboarding(&self, addr: &SocketAddr) -> bool {
        let peers = self.peers.lock().unwrap();
        peers
            .get(addr)
            .and_then(|p| p.last_sound_at)
            .map(|t| t.elapsed() < Duration::from_millis(260))
            .unwrap_or(false)
    }

    pub fn process_mic_frame_48k(
        &self,
        frame_buf: &mut [f32],
        adpcm: &mut ImaAdpcmState,
        seq: &mut u32,
        gate_hangover_frames: &mut u32,
        net_tx: &Sender<OutboundAudio>,
    ) {
        let settings = self.settings.lock().unwrap().clone();
        let gain = settings.mic_gain;
        for s in frame_buf.iter_mut() {
            *s = (*s * gain).clamp(-1.0, 1.0);
        }
        let rms = (frame_buf.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
        self.mic_level_bits.store(rms.to_bits(), Ordering::Relaxed);

        let muted = self.muted.load(Ordering::Relaxed);
        let transmit = if muted {
            *gate_hangover_frames = 0;
            false
        } else if settings.push_to_talk {
            self.ptt_held.load(Ordering::Relaxed)
        } else if rms >= settings.vad_threshold {
            *gate_hangover_frames = 12; // ~240ms smooth hangover
            true
        } else if *gate_hangover_frames > 0 {
            *gate_hangover_frames -= 1;
            true
        } else {
            false
        };

        self.mic_transmitting.store(transmit, Ordering::Relaxed);

        if transmit {
            let encoded = adpcm.encode_frame(frame_buf);
            *seq = seq.wrapping_add(1);
            let _ = net_tx.try_send(OutboundAudio {
                kind: AudioKind::Voice,
                seq: *seq,
                adpcm: encoded,
            });
        }
    }

    pub fn pull_output_sample_48k(&self) -> f32 {
        let settings = self.settings.lock().unwrap().clone();
        let deafened = self.deafened.load(Ordering::Relaxed);
        let mut mix = 0.0_f32;

        if !deafened {
            {
                let mut sb = self.local_sb_queue.lock().unwrap();
                if let Some(s) = sb.pop_front() {
                    mix += s * settings.local_soundboard_volume;
                }
            }
            {
                let mut peers = self.peers.lock().unwrap();
                for peer in peers.values_mut() {
                    if !peer.muted {
                        if let Some(v) = peer.voice_queue.pop_front() {
                            mix += v * peer.voice_volume * settings.master_voice_volume;
                        }
                    }
                    if !peer.soundboard_muted {
                        if let Some(s) = peer.sound_queue.pop_front() {
                            mix += s * settings.remote_soundboard_volume;
                        }
                    }
                }
            }
        }
        mix.tanh()
    }
}

pub struct AudioEngine {
    pub shared: Arc<AudioShared>,
    net_audio_tx: Sender<OutboundAudio>,
    #[cfg(target_os = "linux")]
    pipewire_session: Option<crate::audio_pipewire::PipeWireSession>,
    input_stream: Option<Stream>,
    output_stream: Option<Stream>,
    pub backend_name: &'static str,
    pub input_error: Option<String>,
    pub output_error: Option<String>,
}

impl AudioEngine {
    pub fn start(
        settings: AudioSettings,
        input_device_name: Option<&str>,
        output_device_name: Option<&str>,
        net_audio_tx: Sender<OutboundAudio>,
    ) -> Self {
        let shared = AudioShared::new(settings);
        spawn_soundboard_pacer(Arc::clone(&shared), net_audio_tx.clone());

        let mut engine = Self {
            shared,
            net_audio_tx,
            #[cfg(target_os = "linux")]
            pipewire_session: None,
            input_stream: None,
            output_stream: None,
            backend_name: "cpal",
            input_error: None,
            output_error: None,
        };
        engine.restart_devices(input_device_name, output_device_name);
        engine
    }

    pub fn restart_devices(&mut self, input_name: Option<&str>, output_name: Option<&str>) {
        #[cfg(target_os = "linux")]
        {
            self.pipewire_session = None;
        }
        self.input_stream = None;
        self.output_stream = None;

        #[cfg(target_os = "linux")]
        {
            match crate::audio_pipewire::start_pipewire_audio(
                Arc::clone(&self.shared),
                self.net_audio_tx.clone(),
                input_name,
                output_name,
            ) {
                Ok(session) => {
                    self.pipewire_session = Some(session);
                    self.backend_name = "PipeWire (native)";
                    self.input_error = None;
                    self.output_error = None;
                    return;
                }
                Err(pw_err) => {
                    self.backend_name = "ALSA (cpal fallback)";
                    self.input_error = Some(format!("PipeWire unavailable ({pw_err}); using cpal"));
                }
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            self.backend_name = "WASAPI (cpal)";
        }

        match start_input_stream(
            Arc::clone(&self.shared),
            self.net_audio_tx.clone(),
            input_name,
        ) {
            Ok(s) => {
                self.input_stream = Some(s);
                self.input_error = None;
            }
            Err(e) => {
                self.input_error = Some(e);
            }
        }

        match start_output_stream(Arc::clone(&self.shared), output_name) {
            Ok(s) => {
                self.output_stream = Some(s);
                self.output_error = None;
            }
            Err(e) => {
                self.output_error = Some(e);
            }
        }
    }
}

pub fn list_input_devices() -> Vec<String> {
    #[cfg(target_os = "linux")]
    if let Some((ins, _)) = crate::audio_pipewire::list_pipewire_devices() {
        if !ins.is_empty() {
            return ins;
        }
    }
    let host = cpal::default_host();
    host.input_devices()
        .map(|devs| devs.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

pub fn list_output_devices() -> Vec<String> {
    #[cfg(target_os = "linux")]
    if let Some((_, outs)) = crate::audio_pipewire::list_pipewire_devices() {
        if !outs.is_empty() {
            return outs;
        }
    }
    let host = cpal::default_host();
    host.output_devices()
        .map(|devs| devs.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

fn find_input_device(name: Option<&str>) -> Result<Device, String> {
    let host = cpal::default_host();
    if let Some(target) = name {
        if let Ok(mut devs) = host.input_devices() {
            if let Some(d) = devs.find(|d| d.name().ok().as_deref() == Some(target)) {
                return Ok(d);
            }
        }
    }
    host.default_input_device()
        .ok_or_else(|| "No default audio input device found".to_string())
}

fn find_output_device(name: Option<&str>) -> Result<Device, String> {
    let host = cpal::default_host();
    if let Some(target) = name {
        if let Ok(mut devs) = host.output_devices() {
            if let Some(d) = devs.find(|d| d.name().ok().as_deref() == Some(target)) {
                return Ok(d);
            }
        }
    }
    host.default_output_device()
        .ok_or_else(|| "No default audio output device found".to_string())
}

fn spawn_soundboard_pacer(shared: Arc<AudioShared>, net_tx: Sender<OutboundAudio>) {
    thread::Builder::new()
        .name("soundboard-pacer".into())
        .spawn(move || {
            let frame_dur = Duration::from_millis(20);
            let mut next_tick = Instant::now() + frame_dur;
            let mut adpcm = ImaAdpcmState::default();
            let mut seq: u32 = 0;

            loop {
                let now = Instant::now();
                if next_tick > now {
                    thread::sleep(next_tick - now);
                }
                next_tick += frame_dur;
                if next_tick + Duration::from_millis(100) < Instant::now() {
                    next_tick = Instant::now() + frame_dur;
                }

                let mut mixed = vec![0.0_f32; FRAME_SAMPLES];
                let mut any_active = false;
                {
                    let mut clips = shared.active_clips.lock().unwrap();
                    let mut i = 0;
                    while i < clips.len() {
                        let clip = &mut clips[i];
                        let avail = clip.pcm.len().saturating_sub(clip.cursor);
                        if avail == 0 {
                            clips.swap_remove(i);
                            continue;
                        }
                        any_active = true;
                        let n = avail.min(FRAME_SAMPLES);
                        for j in 0..n {
                            mixed[j] += clip.pcm[clip.cursor + j];
                        }
                        clip.cursor += n;
                        if clip.cursor >= clip.pcm.len() {
                            clips.swap_remove(i);
                        } else {
                            i += 1;
                        }
                    }
                }

                if !any_active {
                    continue;
                }

                for s in &mut mixed {
                    *s = (*s).tanh();
                }

                // Queue for local monitoring
                if !shared.deafened.load(Ordering::Relaxed) {
                    let mut q = shared.local_sb_queue.lock().unwrap();
                    for &s in &mixed {
                        if q.len() >= MAX_LOCAL_SB_QUEUE_SAMPLES {
                            q.pop_front();
                        }
                        q.push_back(s);
                    }
                }

                // Encode and stream to peers
                let encoded = adpcm.encode_frame(&mixed);
                seq = seq.wrapping_add(1);
                let _ = net_tx.try_send(OutboundAudio {
                    kind: AudioKind::Soundboard,
                    seq,
                    adpcm: encoded,
                });
            }
        })
        .expect("spawn soundboard-pacer");
}

fn start_input_stream(
    shared: Arc<AudioShared>,
    net_tx: Sender<OutboundAudio>,
    device_name: Option<&str>,
) -> Result<Stream, String> {
    let device = find_input_device(device_name)?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("Input config error: {e}"))?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let channels = config.channels.max(1) as usize;
    let in_rate = config.sample_rate.0.max(8000);

    let mut frac_pos: f64 = 0.0;
    let step = (in_rate as f64) / (TARGET_SAMPLE_RATE as f64);
    let mut prev_sample: f32 = 0.0;
    let mut frame_buf: Vec<f32> = Vec::with_capacity(FRAME_SAMPLES);
    let mut adpcm = ImaAdpcmState::default();
    let mut seq: u32 = 0;
    let mut gate_hangover_frames: u32 = 0;

    let mut process_mono = move |mono: &[f32]| {
        let mut idx = frac_pos;
        for &cur in mono {
            while idx < 1.0 {
                let interp = prev_sample + (cur - prev_sample) * (idx as f32);
                frame_buf.push(interp);
                if frame_buf.len() >= FRAME_SAMPLES {
                    shared.process_mic_frame_48k(
                        &mut frame_buf,
                        &mut adpcm,
                        &mut seq,
                        &mut gate_hangover_frames,
                        &net_tx,
                    );
                    frame_buf.clear();
                }
                idx += step;
            }
            idx -= 1.0;
            prev_sample = cur;
        }
        frac_pos = idx;
    };

    let err_fn = |err| eprintln!("Audio input stream error: {err}");
    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _| {
                let mono: Vec<f32> = data
                    .chunks_exact(channels)
                    .map(|ch| ch.iter().sum::<f32>() / channels as f32)
                    .collect();
                process_mono(&mono);
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _| {
                let mono: Vec<f32> = data
                    .chunks_exact(channels)
                    .map(|ch| {
                        ch.iter().map(|&s| s as f32 / 32768.0).sum::<f32>() / channels as f32
                    })
                    .collect();
                process_mono(&mono);
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            &config,
            move |data: &[u16], _| {
                let mono: Vec<f32> = data
                    .chunks_exact(channels)
                    .map(|ch| {
                        ch.iter()
                            .map(|&s| (s as f32 - 32768.0) / 32768.0)
                            .sum::<f32>()
                            / channels as f32
                    })
                    .collect();
                process_mono(&mono);
            },
            err_fn,
            None,
        ),
        other => return Err(format!("Unsupported input sample format: {other:?}")),
    }
    .map_err(|e| format!("Build input stream failed: {e}"))?;

    stream
        .play()
        .map_err(|e| format!("Start input stream failed: {e}"))?;
    Ok(stream)
}

fn start_output_stream(shared: Arc<AudioShared>, device_name: Option<&str>) -> Result<Stream, String> {
    let device = find_output_device(device_name)?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("Output config error: {e}"))?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let channels = config.channels.max(1) as usize;
    let out_rate = config.sample_rate.0.max(8000);

    let step = (TARGET_SAMPLE_RATE as f64) / (out_rate as f64);
    let mut frac: f64 = 0.0;
    let mut cur_48k: f32 = 0.0;
    let mut next_48k: f32 = 0.0;

    let mut next_out_sample = move || -> f32 {
        if out_rate == TARGET_SAMPLE_RATE {
            return shared.pull_output_sample_48k();
        }
        while frac >= 1.0 {
            cur_48k = next_48k;
            next_48k = shared.pull_output_sample_48k();
            frac -= 1.0;
        }
        let s = cur_48k + (next_48k - cur_48k) * (frac as f32);
        frac += step;
        s
    };

    let err_fn = |err| eprintln!("Audio output stream error: {err}");
    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                for frame in data.chunks_exact_mut(channels) {
                    let s = next_out_sample();
                    for ch in frame {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            &config,
            move |data: &mut [i16], _| {
                for frame in data.chunks_exact_mut(channels) {
                    let s = (next_out_sample().clamp(-1.0, 1.0) * 32767.0) as i16;
                    for ch in frame {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            &config,
            move |data: &mut [u16], _| {
                for frame in data.chunks_exact_mut(channels) {
                    let s = ((next_out_sample().clamp(-1.0, 1.0) * 32767.0) + 32768.0) as u16;
                    for ch in frame {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        other => return Err(format!("Unsupported output sample format: {other:?}")),
    }
    .map_err(|e| format!("Build output stream failed: {e}"))?;

    stream
        .play()
        .map_err(|e| format!("Start output stream failed: {e}"))?;
    Ok(stream)
}
