/// Target internal sample rate (48 kHz mono).
pub const TARGET_SAMPLE_RATE: u32 = 48_000;
/// Samples per 20 ms voice/soundboard frame at 48 kHz.
pub const FRAME_SAMPLES: usize = 960;

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

const INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

/// Stateful IMA-ADPCM encoder/decoder for low-latency voice & soundboard streaming.
/// Each encoded frame embeds its initial predictor & step index so UDP packet loss
/// never corrupts subsequent frames.
#[derive(Clone, Debug, Default)]
pub struct ImaAdpcmState {
    pub predictor: i32,
    pub step_index: i32,
}

impl ImaAdpcmState {
    fn encode_nibble(&mut self, sample: i16) -> u8 {
        let step = STEP_TABLE[self.step_index as usize];
        let mut diff = sample as i32 - self.predictor;
        let mut code: u8 = 0;

        if diff < 0 {
            code = 8;
            diff = -diff;
        }

        let mut delta = step >> 3;
        if diff >= step {
            code |= 4;
            diff -= step;
            delta += step;
        }
        let step_half = step >> 1;
        if diff >= step_half {
            code |= 2;
            diff -= step_half;
            delta += step_half;
        }
        let step_quarter = step >> 2;
        if diff >= step_quarter {
            code |= 1;
            delta += step_quarter;
        }

        if (code & 8) != 0 {
            self.predictor -= delta;
        } else {
            self.predictor += delta;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.step_index = (self.step_index + INDEX_TABLE[code as usize]).clamp(0, 88);
        code
    }

    fn decode_nibble(&mut self, code: u8) -> i16 {
        let step = STEP_TABLE[self.step_index as usize];
        let mut delta = step >> 3;
        if (code & 4) != 0 {
            delta += step;
        }
        if (code & 2) != 0 {
            delta += step >> 1;
        }
        if (code & 1) != 0 {
            delta += step >> 2;
        }

        if (code & 8) != 0 {
            self.predictor -= delta;
        } else {
            self.predictor += delta;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.step_index = (self.step_index + INDEX_TABLE[(code & 0x0F) as usize]).clamp(0, 88);
        self.predictor as i16
    }

    /// Encode mono f32 samples into `[predictor: i16 LE, step_index: u8, count_hi_or_pad: u8, nibbles...]`.
    /// Also emits sample count (u16 LE) so odd sample counts round-trip cleanly:
    /// Header = 6 bytes: [predictor: i16 LE][step_index: u8][reserved: u8][sample_count: u16 LE]
    pub fn encode_frame(&mut self, samples: &[f32]) -> Vec<u8> {
        let count = samples.len().min(u16::MAX as usize);
        let packed_len = count.div_ceil(2);
        let mut out = Vec::with_capacity(6 + packed_len);
        out.extend_from_slice(&(self.predictor as i16).to_le_bytes());
        out.push(self.step_index as u8);
        out.push(0);
        out.extend_from_slice(&(count as u16).to_le_bytes());

        let mut i = 0;
        while i < count {
            let s0 = (samples[i].clamp(-1.0, 1.0) * 32767.0) as i16;
            let n0 = self.encode_nibble(s0);
            let n1 = if i + 1 < count {
                let s1 = (samples[i + 1].clamp(-1.0, 1.0) * 32767.0) as i16;
                self.encode_nibble(s1)
            } else {
                0
            };
            out.push((n0 & 0x0F) | ((n1 & 0x0F) << 4));
            i += 2;
        }
        out
    }
}

/// Decode a self-contained IMA-ADPCM frame back to mono f32 samples.
pub fn decode_adpcm_frame(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.len() < 6 {
        return None;
    }
    let predictor = i16::from_le_bytes([bytes[0], bytes[1]]) as i32;
    let step_index = (bytes[2] as i32).clamp(0, 88);
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    let payload = &bytes[6..];
    if payload.len() < count.div_ceil(2) {
        return None;
    }

    let mut state = ImaAdpcmState {
        predictor,
        step_index,
    };
    let mut out = Vec::with_capacity(count);
    for &byte in payload {
        if out.len() >= count {
            break;
        }
        let s0 = state.decode_nibble(byte & 0x0F);
        out.push(s0 as f32 / 32768.0);
        if out.len() >= count {
            break;
        }
        let s1 = state.decode_nibble((byte >> 4) & 0x0F);
        out.push(s1 as f32 / 32768.0);
    }
    Some(out)
}

/// Linearly resample a complete mono buffer from `from_rate` to `to_rate`.
pub fn resample_mono(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return input.to_vec();
    }
    let out_len = ((input.len() as f64) * (to_rate as f64) / (from_rate as f64)).round() as usize;
    if out_len == 0 {
        return Vec::new();
    }
    let ratio = (from_rate as f64) / (to_rate as f64);
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) * ratio;
        let idx = pos as usize;
        let frac = (pos - idx as f64) as f32;
        let s0 = input[idx.min(input.len() - 1)];
        let s1 = input[(idx + 1).min(input.len() - 1)];
        out.push(s0 + (s1 - s0) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adpcm_roundtrip_sine() {
        let mut enc = ImaAdpcmState::default();
        let input: Vec<f32> = (0..FRAME_SAMPLES)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48000.0).sin() * 0.5)
            .collect();
        let encoded = enc.encode_frame(&input);
        assert_eq!(encoded.len(), 6 + FRAME_SAMPLES / 2);
        let decoded = decode_adpcm_frame(&encoded).unwrap();
        assert_eq!(decoded.len(), FRAME_SAMPLES);
        let mse: f32 = input
            .iter()
            .zip(decoded.iter())
            .map(|(a, b)| (a - b) * (a - b))
            .sum::<f32>()
            / FRAME_SAMPLES as f32;
        assert!(mse < 0.002, "ADPCM MSE too high: {mse}");
    }

    #[test]
    fn resample_44100_to_48000() {
        let input = vec![0.5_f32; 4410];
        let out = resample_mono(&input, 44100, 48000);
        assert_eq!(out.len(), 4800);
        assert!((out[100] - 0.5).abs() < 1e-4);
    }
}
