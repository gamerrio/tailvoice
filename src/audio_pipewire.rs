use crate::audio::{AudioShared, OutboundAudio};
use crate::codec::{ImaAdpcmState, FRAME_SAMPLES, TARGET_SAMPLE_RATE};
use crossbeam_channel::Sender;
use pipewire as pw;
use pw::{properties::properties, spa};
use spa::param::format::{MediaSubtype, MediaType};
use spa::param::format_utils;
use spa::pod::Pod;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

pub struct PipeWireSession {
    quit_tx: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl PipeWireSession {
    pub fn stop(&mut self) {
        let _ = self.quit_tx.send(());
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PipeWireSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Enumerate PipeWire `(input_sources, output_sinks)` by `node.name`.
/// Returns `None` if PipeWire daemon is unavailable.
pub fn list_pipewire_devices() -> Option<(Vec<String>, Vec<String>)> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).ok()?;
    let context = pw::context::ContextRc::new(&mainloop, None).ok()?;
    let core = context.connect_rc(None).ok()?;
    let registry = core.get_registry().ok()?;

    let inputs = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let outputs = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let done = Rc::new(Cell::new(false));

    let done_c = done.clone();
    let loop_c = mainloop.clone();
    let pending = core.sync(0).ok()?;

    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                done_c.set(true);
                loop_c.quit();
            }
        })
        .register();

    let inputs_c = inputs.clone();
    let outputs_c = outputs.clone();
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != pw::types::ObjectType::Node {
                return;
            }
            let Some(props) = global.props else {
                return;
            };
            let Some(media_class) = props.get("media.class") else {
                return;
            };
            let Some(node_name) = props.get("node.name") else {
                return;
            };
            if media_class.starts_with("Audio/Source") {
                inputs_c.borrow_mut().push(node_name.to_string());
            } else if media_class.starts_with("Audio/Sink") {
                outputs_c.borrow_mut().push(node_name.to_string());
            }
        })
        .register();

    while !done.get() {
        mainloop.run();
    }

    let mut ins = inputs.borrow().clone();
    let mut outs = outputs.borrow().clone();
    ins.sort_by_key(|a| a.to_lowercase());
    outs.sort_by_key(|a| a.to_lowercase());
    ins.dedup();
    outs.dedup();
    Some((ins, outs))
}

struct CaptureState {
    format: spa::param::audio::AudioInfoRaw,
    frac_pos: f64,
    prev_sample: f32,
    frame_buf: Vec<f32>,
    adpcm: ImaAdpcmState,
    seq: u32,
    hangover: u32,
}

struct PlaybackState {
    format: spa::param::audio::AudioInfoRaw,
    frac: f64,
    cur_48k: f32,
    next_48k: f32,
}

pub fn start_pipewire_audio(
    shared: Arc<AudioShared>,
    net_tx: Sender<OutboundAudio>,
    input_target: Option<&str>,
    output_target: Option<&str>,
) -> Result<PipeWireSession, String> {
    let in_target_owned = input_target.map(ToString::to_string);
    let out_target_owned = output_target.map(ToString::to_string);
    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let (ready_tx, ready_rx) = crossbeam_channel::bounded::<Result<(), String>>(1);

    let handle = thread::Builder::new()
        .name("pipewire-audio".into())
        .spawn(move || {
            if let Err(e) = run_pipewire_loop(
                shared,
                net_tx,
                in_target_owned,
                out_target_owned,
                quit_rx,
                ready_tx.clone(),
            ) {
                let _ = ready_tx.try_send(Err(e));
            }
        })
        .map_err(|e| format!("Failed to spawn pipewire thread: {e}"))?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(PipeWireSession {
            quit_tx,
            thread: Some(handle),
        }),
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(e)
        }
        Err(_) => {
            let _ = handle.join();
            Err("PipeWire thread terminated before initializing".into())
        }
    }
}

fn run_pipewire_loop(
    shared: Arc<AudioShared>,
    net_tx: Sender<OutboundAudio>,
    input_target: Option<String>,
    output_target: Option<String>,
    quit_rx: pw::channel::Receiver<()>,
    ready_tx: Sender<Result<(), String>>,
) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| format!("PipeWire MainLoop failed: {e}"))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| format!("PipeWire Context failed: {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| format!("PipeWire connect failed: {e}"))?;

    let loop_quit = mainloop.clone();
    let _quit_watch = quit_rx.attach(mainloop.loop_(), move |_| {
        loop_quit.quit();
    });

    // 1. Capture stream (TailVoice Mic)
    let mut cap_props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::APP_NAME => "TailVoice",
        *pw::keys::NODE_NAME => "TailVoice Mic",
    };
    if let Some(target) = &input_target {
        cap_props.insert(*pw::keys::TARGET_OBJECT, target.as_str());
    }

    let cap_stream = pw::stream::StreamBox::new(&core, "TailVoice Mic", cap_props)
        .map_err(|e| format!("PipeWire capture stream failed: {e}"))?;

    let shared_cap = Arc::clone(&shared);
    let net_tx_cap = net_tx;
    let cap_state = CaptureState {
        format: Default::default(),
        frac_pos: 0.0,
        prev_sample: 0.0,
        frame_buf: Vec::with_capacity(FRAME_SAMPLES),
        adpcm: ImaAdpcmState::default(),
        seq: 0,
        hangover: 0,
    };

    let _cap_listener = cap_stream
        .add_local_listener_with_user_data(cap_state)
        .param_changed(|_, st, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((mtype, msub)) = format_utils::parse_format(param) else {
                return;
            };
            if mtype != MediaType::Audio || msub != MediaSubtype::Raw {
                return;
            }
            let _ = st.format.parse(param);
        })
        .process(move |stream, st| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let byte_len = data.chunk().size() as usize;
            let Some(bytes) = data.data() else { return };
            let usable = byte_len.min(bytes.len());
            let channels = st.format.channels().max(1) as usize;
            let in_rate = st.format.rate().max(8000);
            let step = (in_rate as f64) / (TARGET_SAMPLE_RATE as f64);

            let total_f32 = usable / 4;
            let total_frames = total_f32 / channels;
            for f in 0..total_frames {
                let mut sum = 0.0_f32;
                for c in 0..channels {
                    let off = (f * channels + c) * 4;
                    let sample = f32::from_le_bytes([
                        bytes[off],
                        bytes[off + 1],
                        bytes[off + 2],
                        bytes[off + 3],
                    ]);
                    sum += sample;
                }
                let cur = sum / channels as f32;
                while st.frac_pos < 1.0 {
                    let interp = st.prev_sample + (cur - st.prev_sample) * (st.frac_pos as f32);
                    st.frame_buf.push(interp);
                    if st.frame_buf.len() >= FRAME_SAMPLES {
                        shared_cap.process_mic_frame_48k(
                            &mut st.frame_buf,
                            &mut st.adpcm,
                            &mut st.seq,
                            &mut st.hangover,
                            &net_tx_cap,
                        );
                        st.frame_buf.clear();
                    }
                    st.frac_pos += step;
                }
                st.frac_pos -= 1.0;
                st.prev_sample = cur;
            }
        })
        .register()
        .map_err(|e| format!("PipeWire capture listener failed: {e}"))?;

    let cap_pod_bytes = serialize_audio_format(None, None);
    let mut cap_params = [Pod::from_bytes(&cap_pod_bytes).unwrap()];
    cap_stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut cap_params,
        )
        .map_err(|e| format!("PipeWire capture connect failed: {e}"))?;

    // 2. Playback stream (TailVoice Audio)
    let mut pb_props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::APP_NAME => "TailVoice",
        *pw::keys::NODE_NAME => "TailVoice Audio",
    };
    if let Some(target) = &output_target {
        pb_props.insert(*pw::keys::TARGET_OBJECT, target.as_str());
    }

    let pb_stream = pw::stream::StreamBox::new(&core, "TailVoice Audio", pb_props)
        .map_err(|e| format!("PipeWire playback stream failed: {e}"))?;

    let shared_pb = Arc::clone(&shared);
    let pb_state = PlaybackState {
        format: Default::default(),
        frac: 0.0,
        cur_48k: 0.0,
        next_48k: 0.0,
    };

    let _pb_listener = pb_stream
        .add_local_listener_with_user_data(pb_state)
        .param_changed(|_, st, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((mtype, msub)) = format_utils::parse_format(param) else {
                return;
            };
            if mtype != MediaType::Audio || msub != MediaSubtype::Raw {
                return;
            }
            let _ = st.format.parse(param);
        })
        .process(move |stream, st| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let channels = st.format.channels().max(2) as usize;
            let out_rate = st.format.rate().max(8000);
            let stride = 4 * channels;
            let data = &mut datas[0];
            let n_frames = if let Some(slice) = data.data() {
                // Keep playback chunks crisp (~10ms-20ms max if buffer is huge)
                let max_frames = slice.len() / stride;
                let step = (TARGET_SAMPLE_RATE as f64) / (out_rate as f64);
                for f in 0..max_frames {
                    let s = if out_rate == TARGET_SAMPLE_RATE {
                        shared_pb.pull_output_sample_48k()
                    } else {
                        while st.frac >= 1.0 {
                            st.cur_48k = st.next_48k;
                            st.next_48k = shared_pb.pull_output_sample_48k();
                            st.frac -= 1.0;
                        }
                        let v = st.cur_48k + (st.next_48k - st.cur_48k) * (st.frac as f32);
                        st.frac += step;
                        v
                    };
                    let bytes = s.to_le_bytes();
                    for c in 0..channels {
                        let off = f * stride + c * 4;
                        slice[off..off + 4].copy_from_slice(&bytes);
                    }
                }
                max_frames
            } else {
                0
            };
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as _;
            *chunk.size_mut() = (stride * n_frames) as _;
        })
        .register()
        .map_err(|e| format!("PipeWire playback listener failed: {e}"))?;

    let pb_pod_bytes = serialize_audio_format(Some(TARGET_SAMPLE_RATE), Some(2));
    let mut pb_params = [Pod::from_bytes(&pb_pod_bytes).unwrap()];
    pb_stream
        .connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut pb_params,
        )
        .map_err(|e| format!("PipeWire playback connect failed: {e}"))?;

    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    Ok(())
}

fn serialize_audio_format(rate: Option<u32>, channels: Option<u32>) -> Vec<u8> {
    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
    if let Some(r) = rate {
        audio_info.set_rate(r);
    }
    if let Some(c) = channels {
        audio_info.set_channels(c);
    }
    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .unwrap()
    .0
    .into_inner()
}
