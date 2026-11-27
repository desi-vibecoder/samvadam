use super::ecc::{crc16, decode_bytes_fec, encode_bytes_fec, hamming84_decode_nibble};
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AcousticProfile {
    /// 4-FSK in 1300-2650 Hz (850 Hz wake tone) — best speaker/mic reliability.
    #[default]
    Audible,
    /// 2-FSK in 18200-19200 Hz (17200 Hz wake tone) — discreet near-ultrasonic.
    Ultrasonic,
}

#[derive(Debug, Clone)]
pub struct AcousticConfig {
    pub sample_rate: f32,
    pub profile: AcousticProfile,
    pub amplitude: f32,
}

impl Default for AcousticConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            profile: AcousticProfile::Audible,
            amplitude: 0.45,
        }
    }
}

impl AcousticConfig {
    pub fn new(sample_rate: f32, profile: AcousticProfile) -> Self {
        Self {
            sample_rate,
            profile,
            amplitude: 0.45,
        }
    }

    fn wake_freq(&self) -> f32 {
        match self.profile {
            AcousticProfile::Audible => 850.0,
            AcousticProfile::Ultrasonic => 17_200.0,
        }
    }

    fn tones(&self) -> &'static [f32] {
        match self.profile {
            AcousticProfile::Audible => &[1300.0, 1750.0, 2200.0, 2650.0],
            AcousticProfile::Ultrasonic => &[18_200.0, 19_200.0],
        }
    }

    fn bits_per_symbol(&self) -> usize {
        match self.profile {
            AcousticProfile::Audible => 2,
            AcousticProfile::Ultrasonic => 1,
        }
    }

    fn symbol_samples(&self) -> usize {
        let ms = match self.profile {
            AcousticProfile::Audible => 10.0,
            AcousticProfile::Ultrasonic => 14.0,
        };
        ((self.sample_rate * ms) / 1000.0).round() as usize
    }

    fn wake_symbols(&self) -> usize {
        6
    }

    fn sync_pattern(&self) -> &'static [u8] {
        match self.profile {
            AcousticProfile::Audible => &[0, 3, 1, 2, 0, 3],
            AcousticProfile::Ultrasonic => &[0, 1, 0, 1, 1, 0],
        }
    }
}

/// Goertzel power at target frequency `freq` over `samples`.
fn goertzel_power(samples: &[f32], sample_rate: f32, freq: f32) -> f32 {
    let n = samples.len();
    if n == 0 {
        return 0.0;
    }
    let omega = 2.0 * PI * freq / sample_rate;
    let coeff = 2.0 * omega.cos();
    let mut s_prev = 0.0f32;
    let mut s_prev2 = 0.0f32;
    for &x in samples {
        let s = x + coeff * s_prev - s_prev2;
        s_prev2 = s_prev;
        s_prev = s;
    }
    let power = s_prev2 * s_prev2 + s_prev * s_prev - coeff * s_prev * s_prev2;
    (power.max(0.0)) / (n as f32 * n as f32)
}

pub struct AcousticModulator {
    pub config: AcousticConfig,
}

impl AcousticModulator {
    pub fn new(config: AcousticConfig) -> Self {
        Self { config }
    }

    /// Modulates up to 240 raw bytes into CPFSK float PCM samples in [-1.0, 1.0].
    pub fn modulate(&self, data: &[u8]) -> Vec<f32> {
        let len = data.len().min(240);
        let payload = &data[..len];
        let crc = crc16(payload);

        let mut frame = Vec::with_capacity(1 + len + 2);
        frame.push(len as u8);
        frame.extend_from_slice(payload);
        frame.extend_from_slice(&crc.to_be_bytes());

        let fec = encode_bytes_fec(&frame);
        let bps = self.config.bits_per_symbol();
        let mask = (1u8 << bps) - 1;
        let syms_per_byte = 8 / bps;

        let mut symbols = Vec::with_capacity(
            self.config.wake_symbols()
                + self.config.sync_pattern().len()
                + fec.len() * syms_per_byte,
        );
        symbols.extend_from_slice(self.config.sync_pattern());
        for byte in fec {
            for s in 0..syms_per_byte {
                let sym = (byte >> (s * bps)) & mask;
                symbols.push(sym);
            }
        }

        let sym_n = self.config.symbol_samples();
        let wake_n = self.config.wake_symbols() * sym_n;
        let lead_silence = sym_n * 2;
        let tail_silence = sym_n * 2;
        let total = lead_silence + wake_n + symbols.len() * sym_n + tail_silence;
        let mut out = vec![0.0f32; total];

        let mut phase = 0.0f32;
        let sr = self.config.sample_rate;
        let amp = self.config.amplitude;
        let ramp = (sym_n / 3).max(8);

        let wake_freq = self.config.wake_freq();
        let wake_inc = 2.0 * PI * wake_freq / sr;
        for i in 0..wake_n {
            let env = if i < ramp {
                0.5 * (1.0 - (PI * i as f32 / ramp as f32).cos())
            } else {
                1.0
            };
            out[lead_silence + i] = env * amp * phase.sin();
            phase = (phase + wake_inc) % (2.0 * PI);
        }

        let tones = self.config.tones();
        let mut cursor = lead_silence + wake_n;
        let data_total = symbols.len() * sym_n;
        for (idx, &sym) in symbols.iter().enumerate() {
            let freq = tones[sym as usize % tones.len()];
            let inc = 2.0 * PI * freq / sr;
            for j in 0..sym_n {
                let global_i = idx * sym_n + j;
                let env = if global_i + ramp >= data_total {
                    let rem = data_total - global_i;
                    0.5 * (1.0 - (PI * rem as f32 / ramp as f32).cos())
                } else {
                    1.0
                };
                out[cursor + j] = env * amp * phase.sin();
                phase = (phase + inc) % (2.0 * PI);
            }
            cursor += sym_n;
        }

        out
    }
}

enum DemodState {
    WaitWake { consecutive_hits: usize },
    WaitWakeEnd { steps_in_wake: usize },
    CollectFrame { start_offset: usize },
}

pub struct AcousticDemodulator {
    pub config: AcousticConfig,
    buf: Vec<f32>,
    scan_pos: usize,
    state: DemodState,
    pub last_signal_level: f32,
}

impl AcousticDemodulator {
    pub fn new(config: AcousticConfig) -> Self {
        Self {
            config,
            buf: Vec::with_capacity(48_000 * 4),
            scan_pos: 0,
            state: DemodState::WaitWake {
                consecutive_hits: 0,
            },
            last_signal_level: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.scan_pos = 0;
        self.state = DemodState::WaitWake {
            consecutive_hits: 0,
        };
    }

    pub fn feed(&mut self, samples: &[f32]) -> Vec<Vec<u8>> {
        if samples.is_empty() {
            return Vec::new();
        }
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        self.last_signal_level = (rms * 4.0).clamp(0.0, 1.0);

        self.buf.extend_from_slice(samples);
        let mut frames = Vec::new();
        let sym_n = self.config.symbol_samples();
        let step = (sym_n / 4).max(16);

        loop {
            match self.state {
                DemodState::WaitWake { consecutive_hits } => {
                    if self.scan_pos + sym_n > self.buf.len() {
                        break;
                    }
                    let slice = &self.buf[self.scan_pos..self.scan_pos + sym_n];
                    if self.is_wake_present(slice) {
                        let hits = consecutive_hits + 1;
                        self.scan_pos += step;
                        if hits >= 4 {
                            self.state = DemodState::WaitWakeEnd {
                                steps_in_wake: hits,
                            };
                        } else {
                            self.state = DemodState::WaitWake {
                                consecutive_hits: hits,
                            };
                        }
                    } else {
                        self.scan_pos += step;
                        self.state = DemodState::WaitWake {
                            consecutive_hits: 0,
                        };
                    }
                }
                DemodState::WaitWakeEnd { steps_in_wake } => {
                    if self.scan_pos + sym_n > self.buf.len() {
                        break;
                    }
                    let slice = &self.buf[self.scan_pos..self.scan_pos + sym_n];
                    if self.is_wake_present(slice) && steps_in_wake < 40 {
                        self.scan_pos += step;
                        self.state = DemodState::WaitWakeEnd {
                            steps_in_wake: steps_in_wake + 1,
                        };
                    } else {
                        let search_start = self.scan_pos.saturating_sub(sym_n / 2);
                        self.state = DemodState::CollectFrame {
                            start_offset: search_start,
                        };
                    }
                }
                DemodState::CollectFrame { start_offset } => {
                    let sync_len = self.config.sync_pattern().len();
                    let bps = self.config.bits_per_symbol();
                    let syms_per_byte = 8 / bps;
                    let min_samples = start_offset + (sync_len + syms_per_byte * 2 + 2) * sym_n;
                    if self.buf.len() < min_samples {
                        break;
                    }

                    let Some(aligned) = self.align_sync(start_offset) else {
                        self.scan_pos = start_offset + sym_n;
                        self.state = DemodState::WaitWake {
                            consecutive_hits: 0,
                        };
                        continue;
                    };

                    let data_start = aligned + sync_len * sym_n;
                    let len_syms_end = data_start + 2 * syms_per_byte * sym_n;
                    if self.buf.len() < len_syms_end {
                        break;
                    }
                    let b0 = self.decode_byte(data_start);
                    let b1 = self.decode_byte(data_start + syms_per_byte * sym_n);
                    let (lo, e0) = hamming84_decode_nibble(b0);
                    let (hi, e1) = hamming84_decode_nibble(b1);
                    if e0 || e1 {
                        self.scan_pos = start_offset + sym_n;
                        self.state = DemodState::WaitWake {
                            consecutive_hits: 0,
                        };
                        continue;
                    }
                    let payload_len = (lo | (hi << 4)) as usize;
                    if payload_len == 0 || payload_len > 240 {
                        self.scan_pos = start_offset + sym_n;
                        self.state = DemodState::WaitWake {
                            consecutive_hits: 0,
                        };
                        continue;
                    }

                    let total_raw_bytes = 1 + payload_len + 2;
                    let total_fec_bytes = total_raw_bytes * 2;
                    let frame_end = data_start + total_fec_bytes * syms_per_byte * sym_n;
                    if self.buf.len() < frame_end {
                        break;
                    }

                    let mut fec_bytes = Vec::with_capacity(total_fec_bytes);
                    for i in 0..total_fec_bytes {
                        let off = data_start + i * syms_per_byte * sym_n;
                        fec_bytes.push(self.decode_byte(off));
                    }

                    if let Some(decoded) = decode_bytes_fec(&fec_bytes) {
                        if decoded.len() == total_raw_bytes {
                            let payload = &decoded[1..1 + payload_len];
                            let got_crc = u16::from_be_bytes([
                                decoded[1 + payload_len],
                                decoded[2 + payload_len],
                            ]);
                            if crc16(payload) == got_crc {
                                frames.push(payload.to_vec());
                            }
                        }
                    }

                    self.scan_pos = frame_end;
                    self.state = DemodState::WaitWake {
                        consecutive_hits: 0,
                    };
                }
            }
        }

        let keep_from = match self.state {
            DemodState::CollectFrame { start_offset } => start_offset.min(self.scan_pos),
            _ => self.scan_pos,
        };
        if keep_from > 4096 {
            self.buf.drain(0..keep_from);
            self.scan_pos = self.scan_pos.saturating_sub(keep_from);
            if let DemodState::CollectFrame { start_offset } = &mut self.state {
                *start_offset = start_offset.saturating_sub(keep_from);
            }
        }

        frames
    }

    fn is_wake_present(&self, slice: &[f32]) -> bool {
        let sr = self.config.sample_rate;
        let wake_p = goertzel_power(slice, sr, self.config.wake_freq());
        let data_avg: f32 = self
            .config
            .tones()
            .iter()
            .map(|&f| goertzel_power(slice, sr, f))
            .sum::<f32>()
            / self.config.tones().len() as f32;
        wake_p > 1e-5 && wake_p > data_avg * 2.8
    }

    fn align_sync(&self, base: usize) -> Option<usize> {
        let sym_n = self.config.symbol_samples();
        let sync = self.config.sync_pattern();
        let tones = self.config.tones();
        let sr = self.config.sample_rate;
        let fine_step = (sym_n / 10).max(4);

        let mut best_off = base;
        let mut best_score = f32::MIN;

        let max_search = base + sym_n * 2;
        let mut off = base;
        while off <= max_search {
            if off + sync.len() * sym_n > self.buf.len() {
                break;
            }
            let mut score = 0.0f32;
            let mut matches = 0usize;
            for (i, &expected_sym) in sync.iter().enumerate() {
                let s = &self.buf[off + i * sym_n..off + (i + 1) * sym_n];
                let mut best_t = 0usize;
                let mut best_p = -1.0f32;
                let mut sum_p = 1e-9f32;
                for (ti, &f) in tones.iter().enumerate() {
                    let p = goertzel_power(s, sr, f);
                    sum_p += p;
                    if p > best_p {
                        best_p = p;
                        best_t = ti;
                    }
                }
                if best_t == expected_sym as usize {
                    matches += 1;
                }
                let exp_p = goertzel_power(s, sr, tones[expected_sym as usize]);
                score += exp_p / sum_p;
            }
            if matches >= sync.len() - 1 && score > best_score {
                best_score = score;
                best_off = off;
            }
            off += fine_step;
        }

        if best_score > (sync.len() as f32 * 0.45) {
            Some(best_off)
        } else {
            None
        }
    }

    fn decode_symbol(&self, offset: usize) -> u8 {
        let sym_n = self.config.symbol_samples();
        let slice = &self.buf[offset..offset + sym_n];
        let tones = self.config.tones();
        let sr = self.config.sample_rate;
        let mut best_sym = 0u8;
        let mut best_p = -1.0f32;
        for (i, &f) in tones.iter().enumerate() {
            let p = goertzel_power(slice, sr, f);
            if p > best_p {
                best_p = p;
                best_sym = i as u8;
            }
        }
        best_sym
    }

    fn decode_byte(&self, offset: usize) -> u8 {
        let bps = self.config.bits_per_symbol();
        let syms_per_byte = 8 / bps;
        let sym_n = self.config.symbol_samples();
        let mut val = 0u8;
        for s in 0..syms_per_byte {
            let sym = self.decode_symbol(offset + s * sym_n);
            val |= sym << (s * bps);
        }
        val
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::Rng;

    #[test]
    fn audible_loopback_with_noise_and_arbitrary_offset() {
        let cfg = AcousticConfig::new(48_000.0, AcousticProfile::Audible);
        let modulator = AcousticModulator::new(cfg.clone());
        let mut demod = AcousticDemodulator::new(cfg);

        let payload = b"Samvadam over speaker & mic!";
        let pcm = modulator.modulate(payload);

        let mut rng = rand::thread_rng();
        let mut stream = vec![0.0f32; 731];
        stream.extend_from_slice(&pcm);
        stream.extend(vec![0.0f32; 500]);
        for s in &mut stream {
            *s += rng.gen_range(-0.04f32..0.04f32);
        }

        let mut decoded = Vec::new();
        for chunk in stream.chunks(128) {
            decoded.extend(demod.feed(chunk));
        }
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].as_slice(), payload);
    }

    #[test]
    fn ultrasonic_loopback_works() {
        let cfg = AcousticConfig::new(48_000.0, AcousticProfile::Ultrasonic);
        let modulator = AcousticModulator::new(cfg.clone());
        let mut demod = AcousticDemodulator::new(cfg);

        let payload = b"quiet";
        let pcm = modulator.modulate(payload);
        let mut stream = vec![0.0f32; 313];
        stream.extend_from_slice(&pcm);
        stream.extend(vec![0.0f32; 400]);

        let mut decoded = Vec::new();
        for chunk in stream.chunks(256) {
            decoded.extend(demod.feed(chunk));
        }
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].as_slice(), payload);
    }
}
