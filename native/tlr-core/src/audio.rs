// native/tlr-core/src/audio.rs — Streaming f32le PCM RMS dBFS per-second accumulator.

use napi::bindgen_prelude::Buffer;
use napi_derive::napi;

const DEFAULT_SAMPLE_RATE: usize = 16_000;
const DEFAULT_MAX_SECONDS: usize = 24 * 3600;
const FLOOR_DB: f64 = -90.0;

#[napi]
pub struct PcmRmsAccumulator {
    sample_rate: usize,
    max_seconds: usize,
    rem_bytes: [u8; 4],
    rem_len: usize,
    sum_sq: f64,
    samples_in_sec: usize,
    rms_by_sec: Vec<f64>,
}

#[napi]
impl PcmRmsAccumulator {
    #[napi(constructor)]
    pub fn new(sample_rate: Option<u32>, max_seconds: Option<u32>) -> Self {
        let sr = sample_rate
            .filter(|&v| v >= 1)
            .map(|v| v as usize)
            .unwrap_or(DEFAULT_SAMPLE_RATE);
        let max_s = max_seconds
            .filter(|&v| v >= 1)
            .map(|v| v as usize)
            .unwrap_or(DEFAULT_MAX_SECONDS);
        Self {
            sample_rate: sr,
            max_seconds: max_s,
            rem_bytes: [0u8; 4],
            rem_len: 0,
            sum_sq: 0.0,
            samples_in_sec: 0,
            rms_by_sec: Vec::new(),
        }
    }

    #[inline]
    fn rms_to_db(sum_sq: f64, count: usize) -> f64 {
        if count == 0 || sum_sq <= 0.0 {
            return FLOOR_DB;
        }
        let rms = (sum_sq / (count as f64)).sqrt();
        if !rms.is_finite() || rms <= 0.0 {
            FLOOR_DB
        } else {
            (20.0 * rms.log10()).max(FLOOR_DB)
        }
    }

    #[inline]
    fn push_sample(&mut self, v: f32) {
        if self.rms_by_sec.len() >= self.max_seconds {
            return;
        }
        if v.is_finite() {
            let vf = v as f64;
            self.sum_sq += vf * vf;
        }
        self.samples_in_sec += 1;
        if self.samples_in_sec >= self.sample_rate {
            let db = Self::rms_to_db(self.sum_sq, self.samples_in_sec);
            self.rms_by_sec.push(db);
            self.sum_sq = 0.0;
            self.samples_in_sec = 0;
        }
    }

    #[napi]
    pub fn push(&mut self, chunk: Buffer) {
        let bytes = chunk.as_ref();
        if bytes.is_empty() || self.rms_by_sec.len() >= self.max_seconds {
            return;
        }
        let mut i = 0usize;
        if self.rem_len > 0 {
            while i < bytes.len() && self.rem_len < 4 {
                self.rem_bytes[self.rem_len] = bytes[i];
                self.rem_len += 1;
                i += 1;
            }
            if self.rem_len == 4 {
                let v = f32::from_le_bytes(self.rem_bytes);
                self.rem_len = 0;
                self.push_sample(v);
                if self.rms_by_sec.len() >= self.max_seconds {
                    return;
                }
            }
        }

        let rest = &bytes[i..];
        let full_bytes = (rest.len() / 4) * 4;
        #[allow(clippy::chunks_exact_to_as_chunks)]
        for c in rest[..full_bytes].chunks_exact(4) {
            let v = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            self.push_sample(v);
            if self.rms_by_sec.len() >= self.max_seconds {
                return;
            }
        }
        let tail = &rest[full_bytes..];
        if !tail.is_empty() {
            self.rem_bytes[..tail.len()].copy_from_slice(tail);
            self.rem_len = tail.len();
        }
    }

    #[napi]
    pub fn finish(&mut self) -> Vec<f64> {
        let min_tail = (self.sample_rate / 4).max(1);
        if self.samples_in_sec >= min_tail && self.rms_by_sec.len() < self.max_seconds {
            let db = Self::rms_to_db(self.sum_sq, self.samples_in_sec);
            self.rms_by_sec.push(db);
        }
        self.sum_sq = 0.0;
        self.samples_in_sec = 0;
        self.rem_len = 0;
        std::mem::take(&mut self.rms_by_sec)
    }
}

#[napi]
pub fn compute_pcm_rms_native(
    chunk: Buffer,
    sample_rate: Option<u32>,
    max_seconds: Option<u32>,
) -> Vec<f64> {
    let mut acc = PcmRmsAccumulator::new(sample_rate, max_seconds);
    acc.push(chunk);
    acc.finish()
}
