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

const MAX_VOICE_QUEUE_SAMPLES: usize = FRAME_SAMPLES * 12; // 240 ms jitter buffer
const MAX_SOUNDBOARD_QUEUE_SAMPLES: usize = FRAME_SAMPLES * 16; // 320 ms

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
    pub music_volume: f32,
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
            music_volume: 0.85,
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
    /// A remote stream only starts once a little audio has queued up. Without
    /// this pre-roll the queue sits right at empty and any scheduling or
    /// network jitter drops a gap into the output.
    voice_started: bool,
    sound_started: bool,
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
            voice_started: false,
            sound_started: false,
        }
    }
}

struct ActiveSoundClip {
    pcm: Arc<Vec<f32>>,
    /// Position used by the network pacer when encoding frames for peers.
    net_cursor: usize,
    /// Position used by the local monitor mixer. It runs on the audio device
    /// clock instead of the pacer's wall clock, so the sound you hear locally
    /// can never drift into a periodic underrun.
    monitor_cursor: usize,
    /// Set once the pacer has sent the whole clip. Kept so the local monitor
    /// can still finish rendering from its own (slightly behind) cursor.
    net_done_at: Option<Instant>,
}

struct MusicClip {
    pcm: Arc<Vec<f32>>,
    net_cursor: usize,
    monitor_cursor: usize,
    net_done_at: Option<Instant>,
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
    music: Mutex<Option<MusicClip>>,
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
            music: Mutex::new(None),
        })
    }

    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level_bits.load(Ordering::Relaxed))
    }

    pub fn play_sound_clip(&self, pcm: Arc<Vec<f32>>) {
        self.active_clips.lock().unwrap().push(ActiveSoundClip {
            pcm,
            net_cursor: 0,
            monitor_cursor: 0,
            net_done_at: None,
        });
    }

    pub fn stop_all_sounds(&self) {
        self.active_clips.lock().unwrap().clear();
    }

    /// Set the music gain (0.0–2.0). Applied both to the local monitor mix in
    /// `fill_output_48k` and to the frames the pacer sends peers, so moving
    /// the slider is audible immediately in both places.
    pub fn music_set_volume(&self, vol: f32) {
        self.settings.lock().unwrap().music_volume = vol.clamp(0.0, 2.0);
    }

    pub fn music_volume(&self) -> f32 {
        self.settings.lock().unwrap().music_volume
    }

    pub fn music_play(&self, pcm: Arc<Vec<f32>>) {
        *self.music.lock().unwrap() = Some(MusicClip {
            pcm,
            net_cursor: 0,
            monitor_cursor: 0,
            net_done_at: None,
        });
    }

    pub fn music_stop(&self) {
        *self.music.lock().unwrap() = None;
    }

    /// True while either cursor still has samples to render/send.
    pub fn music_is_active(&self) -> bool {
        match &*self.music.lock().unwrap() {
            Some(clip) => {
                clip.monitor_cursor < clip.pcm.len() || clip.net_cursor < clip.pcm.len()
            }
            None => false,
        }
    }

    #[allow(dead_code)]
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
                // A new utterance gets a fresh pre-roll; continuous speech
                // keeps the existing buffer primed.
                if entry
                    .last_voice_at
                    .map(|t| t.elapsed() > Duration::from_millis(150))
                    .unwrap_or(true)
                {
                    entry.voice_started = false;
                }
                // Drop a whole frame when the jitter buffer is full instead of
                // sliding it one sample at a time. The old per-sample slide
                // created a small discontinuity on every 20 ms packet under
                // load, which is exactly the crackle users heard.
                if entry.voice_queue.len() + samples.len() > MAX_VOICE_QUEUE_SAMPLES {
                    let drop = (entry.voice_queue.len() + samples.len())
                        .saturating_sub(MAX_VOICE_QUEUE_SAMPLES)
                        .min(entry.voice_queue.len());
                    entry.voice_queue.drain(..drop);
                }
                entry.voice_queue.extend(samples);
                entry.last_voice_at = Some(Instant::now());
            }
            AudioKind::Soundboard => {
                if entry.soundboard_muted {
                    return;
                }
                if entry
                    .last_sound_at
                    .map(|t| t.elapsed() > Duration::from_millis(150))
                    .unwrap_or(true)
                {
                    entry.sound_started = false;
                }
                if entry.sound_queue.len() + samples.len() > MAX_SOUNDBOARD_QUEUE_SAMPLES {
                    let drop = (entry.sound_queue.len() + samples.len())
                        .saturating_sub(MAX_SOUNDBOARD_QUEUE_SAMPLES)
                        .min(entry.sound_queue.len());
                    entry.sound_queue.drain(..drop);
                }
                entry.sound_queue.extend(samples);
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
            entry.voice_started = false;
        }
    }

    pub fn set_peer_soundboard_muted(&self, addr: SocketAddr, muted: bool) {
        let mut peers = self.peers.lock().unwrap();
        let entry = peers.entry(addr).or_default();
        entry.soundboard_muted = muted;
        if muted {
            entry.sound_queue.clear();
            entry.sound_started = false;
        }
    }

    #[allow(dead_code)]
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

    #[allow(dead_code)]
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

    /// Fill a block of 48 kHz output samples while taking the mixer locks only
    /// once per block. The old per-sample locking/cloning caused audible
    /// stutter whenever the UI or network thread touched the same mutexes.
    pub fn fill_output_48k(&self, out: &mut [f32]) {
        let settings = self.settings.lock().unwrap().clone();

        let mut clips = self.active_clips.lock().unwrap();
        let mut music = self.music.lock().unwrap();
        if self.deafened.load(Ordering::Relaxed) {
            // Keep local monitoring aligned with the network pacer so that
            // undeafening never replays audio that has already gone out.
            for clip in clips.iter_mut() {
                clip.monitor_cursor = clip.net_cursor;
            }
            if let Some(clip) = music.as_mut() {
                clip.monitor_cursor = clip.net_cursor;
            }
            out.fill(0.0);
            return;
        }

        let mut peers = self.peers.lock().unwrap();
        for sample in out.iter_mut() {
            let mut mix = 0.0_f32;
            // The local soundboard is rendered straight from the decoded PCM on
            // the audio device clock. It used to be fed through a 20 ms queue
            // driven by `thread::sleep`, and the tiny clock mismatch between
            // that timer and the sound card made the queue starve (and refill)
            // roughly once a second.
            for clip in clips.iter_mut() {
                if let Some(&s) = clip.pcm.get(clip.monitor_cursor) {
                    mix += s * settings.local_soundboard_volume;
                    clip.monitor_cursor += 1;
                }
            }
            if let Some(clip) = music.as_mut() {
                if let Some(&s) = clip.pcm.get(clip.monitor_cursor) {
                    mix += s * settings.music_volume;
                    clip.monitor_cursor += 1;
                }
            }
            for peer in peers.values_mut() {
                if !peer.muted {
                    if peer.voice_started || peer.voice_queue.len() >= FRAME_SAMPLES * 2 {
                        peer.voice_started = true;
                        if let Some(v) = peer.voice_queue.pop_front() {
                            mix += v * peer.voice_volume * settings.master_voice_volume;
                        }
                    }
                }
                if !peer.soundboard_muted {
                    if peer.sound_started || peer.sound_queue.len() >= FRAME_SAMPLES * 2 {
                        peer.sound_started = true;
                        if let Some(s) = peer.sound_queue.pop_front() {
                            mix += s * settings.remote_soundboard_volume;
                        }
                    }
                }
            }
            *sample = mix.tanh();
        }
        clips.retain(|clip| {
            clip.monitor_cursor < clip.pcm.len() || clip.net_cursor < clip.pcm.len()
        });
        let music_done = match &*music {
            Some(clip) => {
                clip.monitor_cursor >= clip.pcm.len() && clip.net_cursor >= clip.pcm.len()
            }
            None => false,
        };
        if music_done {
            *music = None;
        }
    }
}

/// Block-based 48 kHz -> device-rate resampler shared by the cpal and PipeWire
/// output backends. It pulls mixer output in 512-sample blocks, never one
/// sample at a time, so the realtime callback does not fight producers for the
/// mixer locks on every single frame.
pub struct OutputResampler {
    /// Source samples consumed per output sample (48 kHz / device rate).
    step: f64,
    frac: f64,
    current: f32,
    next: f32,
    primed: bool,
    buffer: Vec<f32>,
    pos: usize,
}

impl OutputResampler {
    pub fn new(step: f64) -> Self {
        Self {
            step,
            frac: 0.0,
            current: 0.0,
            next: 0.0,
            primed: false,
            buffer: Vec::new(),
            pos: 0,
        }
    }

    fn next_source(&mut self, shared: &AudioShared) -> f32 {
        if self.pos >= self.buffer.len() {
            self.buffer.resize(512, 0.0);
            shared.fill_output_48k(&mut self.buffer);
            self.pos = 0;
        }
        let sample = self.buffer[self.pos];
        self.pos += 1;
        sample
    }

    pub fn render(&mut self, shared: &AudioShared, frames: usize, out: &mut [f32]) {
        if self.step == 1.0 {
            shared.fill_output_48k(&mut out[..frames]);
            return;
        }
        if !self.primed {
            self.current = self.next_source(shared);
            self.next = self.next_source(shared);
            self.primed = true;
        }
        for sample in out[..frames].iter_mut() {
            *sample = self.current + (self.next - self.current) * self.frac as f32;
            self.frac += self.step;
            while self.frac >= 1.0 {
                self.frac -= 1.0;
                self.current = self.next;
                self.next = self.next_source(shared);
            }
        }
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
                    let deafened = shared.deafened.load(Ordering::Relaxed);
                    let mut i = 0;
                    while i < clips.len() {
                        let clip = &mut clips[i];
                        let avail = clip.pcm.len().saturating_sub(clip.net_cursor);
                        if avail == 0 {
                            // The network copy is done. Keep the clip around
                            // until the audio-clock monitor has rendered it too
                            // (short clips must not disappear before they are
                            // heard); fall back to a timeout when no output
                            // stream is draining the monitor cursor.
                            let monitor_done = clip.monitor_cursor >= clip.pcm.len();
                            let stalled = clip
                                .net_done_at
                                .map(|t| t.elapsed() > Duration::from_secs(2))
                                .unwrap_or(true);
                            if monitor_done || stalled || deafened {
                                clips.swap_remove(i);
                            } else {
                                i += 1;
                            }
                            continue;
                        }
                        any_active = true;
                        let n = avail.min(FRAME_SAMPLES);
                        for j in 0..n {
                            mixed[j] += clip.pcm[clip.net_cursor + j];
                        }
                        clip.net_cursor += n;
                        if clip.net_cursor >= clip.pcm.len() {
                            clip.net_done_at = Some(Instant::now());
                        }
                        i += 1;
                    }
                }

                // Music rides the same Soundboard wire kind as the
                // soundboard, at the music gain, so no protocol change is
                // needed and peers hear the volume change too.
                {
                    let music_vol = shared.music_volume();
                    let deafened = shared.deafened.load(Ordering::Relaxed);
                    let mut music = shared.music.lock().unwrap();
                    let done = match music.as_mut() {
                        Some(clip) => {
                            let avail = clip.pcm.len().saturating_sub(clip.net_cursor);
                            if avail == 0 {
                                let monitor_done =
                                    clip.monitor_cursor >= clip.pcm.len();
                                let stalled = clip
                                    .net_done_at
                                    .map(|t| t.elapsed() > Duration::from_secs(2))
                                    .unwrap_or(true);
                                monitor_done || stalled || deafened
                            } else {
                                any_active = true;
                                let n = avail.min(FRAME_SAMPLES);
                                for j in 0..n {
                                    mixed[j] += clip.pcm[clip.net_cursor + j] * music_vol;
                                }
                                clip.net_cursor += n;
                                if clip.net_cursor >= clip.pcm.len() {
                                    clip.net_done_at = Some(Instant::now());
                                }
                                false
                            }
                        }
                        None => false,
                    };
                    if done {
                        *music = None;
                    }
                }

                if !any_active {
                    continue;
                }

                for s in &mut mixed {
                    *s = (*s).tanh();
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
                    .map(|ch| ch.iter().map(|&s| s as f32 / 32768.0).sum::<f32>() / channels as f32)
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

fn start_output_stream(
    shared: Arc<AudioShared>,
    device_name: Option<&str>,
) -> Result<Stream, String> {
    let device = find_output_device(device_name)?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("Output config error: {e}"))?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let channels = config.channels.max(1) as usize;
    let out_rate = config.sample_rate.0.max(8000);

    let step = (TARGET_SAMPLE_RATE as f64) / (out_rate as f64);
    let mut resampler = OutputResampler::new(step);

    // Render a whole output callback in one lock-light pass. The previous
    // sample-at-a-time closure cloned settings and re-locked the peer map for
    // every sample, which produced seams and stutter under load.
    let render_mono = move |frames: usize| -> Vec<f32> {
        let mut block = vec![0.0_f32; frames];
        resampler.render(&shared, frames, &mut block);
        block
    };

    let err_fn = |err| eprintln!("Audio output stream error: {err}");
    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut render_mono = render_mono;
            device.build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    let frames = data.len() / channels;
                    let block = render_mono(frames);
                    for (frame, s) in data.chunks_exact_mut(channels).zip(block) {
                        for ch in frame {
                            *ch = s;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut render_mono = render_mono;
            device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    let frames = data.len() / channels;
                    let block = render_mono(frames);
                    for (frame, s) in data.chunks_exact_mut(channels).zip(block) {
                        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                        for ch in frame {
                            *ch = v;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut render_mono = render_mono;
            device.build_output_stream(
                &config,
                move |data: &mut [u16], _| {
                    let frames = data.len() / channels;
                    let block = render_mono(frames);
                    for (frame, s) in data.chunks_exact_mut(channels).zip(block) {
                        let v = ((s.clamp(-1.0, 1.0) * 32767.0) + 32768.0) as u16;
                        for ch in frame {
                            *ch = v;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        other => return Err(format!("Unsupported output sample format: {other:?}")),
    }
    .map_err(|e| format!("Build output stream failed: {e}"))?;

    stream
        .play()
        .map_err(|e| format!("Start output stream failed: {e}"))?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_settings() -> AudioSettings {
        AudioSettings {
            local_soundboard_volume: 1.0,
            ..AudioSettings::default()
        }
    }

    #[test]
    fn local_soundboard_is_contiguous_across_irregular_blocks() {
        let shared = AudioShared::new(test_settings());
        let total = FRAME_SAMPLES * 3;
        shared.play_sound_clip(Arc::new(vec![0.5; total]));

        let mut out = vec![0.0_f32; total];
        let mut filled = 0;
        for &want in &[137usize, 500, 999, total] {
            let n = want.min(total - filled);
            shared.fill_output_48k(&mut out[filled..filled + n]);
            filled += n;
        }
        assert_eq!(filled, total);
        let expected = 0.5_f32.tanh();
        assert!(
            out.iter().all(|s| (*s - expected).abs() < 1e-6),
            "local monitoring had gaps or discontinuities"
        );
    }

    #[test]
    fn music_set_volume_changes_audible_gain() {
        // Small samples keep tanh() near-linear so gain ratios stay readable.
        let render = |vol: f32| {
            let shared = AudioShared::new(AudioSettings::default());
            shared.music_set_volume(vol);
            assert_eq!(shared.music_volume(), vol);
            shared.music_play(Arc::new(vec![0.1; FRAME_SAMPLES]));
            let mut out = vec![0.0_f32; FRAME_SAMPLES];
            shared.fill_output_48k(&mut out);
            out[0]
        };
        let silent = render(0.0);
        let half = render(0.5);
        let full = render(1.0);
        assert!(silent.abs() < 1e-9, "volume 0 must be silent, got {silent}");
        assert!(half.abs() > 0.01 && full.abs() > half.abs());
        let ratio = full / half;
        assert!(
            (ratio - 2.0).abs() < 0.05,
            "doubling music_set_volume should ~double gain, ratio={ratio}"
        );
        // Clamped to the documented 0.0–2.0 range.
        let shared = AudioShared::new(AudioSettings::default());
        shared.music_set_volume(9.0);
        assert_eq!(shared.music_volume(), 2.0);
    }

    #[test]
    fn remote_voice_waits_for_a_preroll_frame() {
        let shared = AudioShared::new(AudioSettings::default());
        let addr: SocketAddr = "127.0.0.1:40001".parse().unwrap();
        let frame = ImaAdpcmState::default().encode_frame(&[0.5; FRAME_SAMPLES]);

        shared.push_remote_audio(addr, AudioKind::Voice, &frame);
        let mut out = vec![0.0_f32; FRAME_SAMPLES];
        shared.fill_output_48k(&mut out);
        assert!(
            out.iter().all(|s| s.abs() < 1e-9),
            "voice started before the jitter buffer had a cushion"
        );

        shared.push_remote_audio(addr, AudioKind::Voice, &frame);
        shared.fill_output_48k(&mut out);
        assert!(out.iter().any(|s| s.abs() > 0.01), "voice never started");
    }
}
