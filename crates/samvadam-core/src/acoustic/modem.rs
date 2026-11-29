use super::ecc::{crc16, decode_bytes_fec, encode_bytes_fec, hamming84_decode_nibble};
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AcousticProfile {
    /// Dual-bank 4x4 MFSK (4 bits/symbol): Low [1050,1300,1750,2050] + High [2450,2850,3300,3700] Hz,
    /// Wake 780 Hz, 16 ms symbols. Fast, harmonic-safe, and resilient to room reverb.
    #[default]
    Audible,
    /// 2-FSK in 18200-19200 Hz (17200 Hz wake tone), 16 ms symbols — discreet near-ultrasonic.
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
            amplitude: 0.55,
        }
    }
}

impl AcousticConfig {
    pub fn new(sample_rate: f32, profile: AcousticProfile) -> Self {
        Self {
            sample_rate,
            profile,
            amplitude: 0.55,
        }
    }

    fn wake_freq(&self) -> f32 {
        match self.profile {
            AcousticProfile::Audible => 780.0,
            AcousticProfile::Ultrasonic => 17_200.0,
        }
    }

    fn low_tones(&self) -> &'static [f32] {
        match self.profile {
            AcousticProfile::Audible => &[1050.0, 1300.0, 1750.0, 2050.0],
            AcousticProfile::Ultrasonic => &[18_200.0, 19_200.0],
        }
    }

    fn high_tones(&self) -> Option<&'static [f32]> {
        match self.profile {
            AcousticProfile::Audible => Some(&[2450.0, 2850.0, 3300.0, 3700.0]),
            AcousticProfile::Ultrasonic => None,
        }
    }

    fn bits_per_symbol(&self) -> usize {
        match self.profile {
            AcousticProfile::Audible => 4,
            AcousticProfile::Ultrasonic => 1,
        }
    }

    fn symbol_samples(&self) -> usize {
        ((self.sample_rate * 16.0) / 1000.0).round() as usize
    }

    fn wake_symbols(&self) -> usize {
        6
    }

    /// Sync pattern exercises both banks and maximizes tone transitions.
    fn sync_pattern(&self) -> &'static [u8] {
        match self.profile {
            // Each nibble is `lo | (hi << 2)`
            AcousticProfile::Audible => &[0x0, 0xF, 0x9, 0x6, 0xC, 0x3],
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

    /// Modulates up to 240 raw bytes into continuous-phase FSK float PCM samples in [-1.0, 1.0].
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

        let mut symbols =
            Vec::with_capacity(self.config.sync_pattern().len() + fec.len() * syms_per_byte);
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
        let tail_silence = sym_n * 3;
        let total = lead_silence + wake_n + symbols.len() * sym_n + tail_silence;
        let mut out = vec![0.0f32; total];

        let sr = self.config.sample_rate;
        let amp = self.config.amplitude;
        let ramp = (sym_n / 4).max(8);

        // Wake burst
        let mut phase_wake = 0.0f32;
        let wake_inc = 2.0 * PI * self.config.wake_freq() / sr;
        for i in 0..wake_n {
            let env = if i < ramp {
                0.5 * (1.0 - (PI * i as f32 / ramp as f32).cos())
            } else if i + ramp >= wake_n {
                let rem = wake_n - i;
                0.5 * (1.0 - (PI * rem as f32 / ramp as f32).cos())
            } else {
                1.0
            };
            out[lead_silence + i] = env * amp * phase_wake.sin();
            phase_wake = (phase_wake + wake_inc) % (2.0 * PI);
        }

        // Data symbols (continuous-phase per bank)
        let low_tones = self.config.low_tones();
        let high_tones = self.config.high_tones();
        let mut phase_lo = 0.0f32;
        let mut phase_hi = 0.0f32;
        let mut cursor = lead_silence + wake_n;
        let data_total = symbols.len() * sym_n;

        for (idx, &sym) in symbols.iter().enumerate() {
            let (inc_lo, inc_hi) = if let Some(hi) = high_tones {
                let lo_idx = (sym & 0x03) as usize;
                let hi_idx = ((sym >> 2) & 0x03) as usize;
                (
                    2.0 * PI * low_tones[lo_idx] / sr,
                    Some(2.0 * PI * hi[hi_idx] / sr),
                )
            } else {
                (
                    2.0 * PI * low_tones[sym as usize % low_tones.len()] / sr,
                    None,
                )
            };

            for j in 0..sym_n {
                let global_i = idx * sym_n + j;
                let env = if global_i < ramp {
                    0.5 * (1.0 - (PI * global_i as f32 / ramp as f32).cos())
                } else if global_i + ramp >= data_total {
                    let rem = data_total - global_i;
                    0.5 * (1.0 - (PI * rem as f32 / ramp as f32).cos())
                } else {
                    1.0
                };
                let sample = if let Some(hi_step) = inc_hi {
                    let s = 0.5 * (phase_lo.sin() + phase_hi.sin());
                    phase_hi = (phase_hi + hi_step) % (2.0 * PI);
                    s
                } else {
                    phase_lo.sin()
                };
                out[cursor + j] = env * amp * sample;
                phase_lo = (phase_lo + inc_lo) % (2.0 * PI);
            }
            cursor += sym_n;
        }

        out
    }
}

#[derive(Debug, Clone, Default)]
pub struct AcousticStats {
    pub wake_hits: u32,
    pub sync_hits: u32,
    pub frames_ok: u32,
    pub crc_errors: u32,
    pub fec_errors: u32,
    pub last_event: String,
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
    pub stats: AcousticStats,
}

impl AcousticDemodulator {
    pub fn new(config: AcousticConfig) -> Self {
        Self {
            config,
            buf: Vec::with_capacity(48_000 * 8),
            scan_pos: 0,
            state: DemodState::WaitWake {
                consecutive_hits: 0,
            },
            last_signal_level: 0.0,
            stats: AcousticStats::default(),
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
        self.last_signal_level = (rms * 5.0).clamp(0.0, 1.0);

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
                            self.stats.wake_hits += 1;
                            self.stats.last_event = "Wake tone detected".into();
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
                    if self.is_wake_present(slice) && steps_in_wake < 45 {
                        self.scan_pos += step;
                        self.state = DemodState::WaitWakeEnd {
                            steps_in_wake: steps_in_wake + 1,
                        };
                    } else {
                        // Generous backward margin handles early exit; forward search in align_sync handles reverb
                        let search_start = self.scan_pos.saturating_sub(sym_n * 2);
                        self.state = DemodState::CollectFrame {
                            start_offset: search_start,
                        };
                    }
                }
                DemodState::CollectFrame { start_offset } => {
                    let sync_len = self.config.sync_pattern().len();
                    let bps = self.config.bits_per_symbol();
                    let syms_per_byte = 8 / bps;
                    // Wait until full sync search window + 2 length FEC bytes are buffered
                    let min_samples = start_offset + (sync_len + syms_per_byte * 2 + 6) * sym_n;
                    if self.buf.len() < min_samples {
                        break;
                    }

                    let Some(aligned) = self.align_sync(start_offset) else {
                        self.scan_pos = start_offset + sym_n * 2;
                        self.stats.last_event = "Wake without sync".into();
                        self.state = DemodState::WaitWake {
                            consecutive_hits: 0,
                        };
                        continue;
                    };

                    self.stats.sync_hits += 1;
                    let data_start = aligned + sync_len * sym_n;
                    let len_syms_end = data_start + 2 * syms_per_byte * sym_n;
                    if self.buf.len() < len_syms_end {
                        break;
                    }
                    let b0 = self.decode_byte_at(data_start);
                    let b1 = self.decode_byte_at(data_start + syms_per_byte * sym_n);
                    let (lo, e0) = hamming84_decode_nibble(b0);
                    let (hi, e1) = hamming84_decode_nibble(b1);
                    if e0 || e1 {
                        self.stats.fec_errors += 1;
                        self.stats.last_event = "Header FEC error".into();
                        self.scan_pos = data_start + sym_n;
                        self.state = DemodState::WaitWake {
                            consecutive_hits: 0,
                        };
                        continue;
                    }
                    let payload_len = (lo | (hi << 4)) as usize;
                    if payload_len == 0 || payload_len > 240 {
                        self.stats.fec_errors += 1;
                        self.stats.last_event = format!("Invalid len {payload_len}");
                        self.scan_pos = data_start + sym_n;
                        self.state = DemodState::WaitWake {
                            consecutive_hits: 0,
                        };
                        continue;
                    }

                    let total_raw_bytes = 1 + payload_len + 2;
                    let total_fec_bytes = total_raw_bytes * 2;
                    let total_data_syms = total_fec_bytes * syms_per_byte;
                    let margin = sym_n / 2;
                    let frame_end_needed = data_start + total_data_syms * sym_n + margin;
                    if self.buf.len() < frame_end_needed {
                        break;
                    }

                    // Decode all symbols with damped symbol-clock PLL tracking
                    let mut syms = Vec::with_capacity(total_data_syms);
                    let mut cur_pos = data_start as isize;
                    let delta = (sym_n / 12).max(2) as isize;
                    for _ in 0..total_data_syms {
                        let center_off = cur_pos.max(0) as usize;
                        let (sym, q_center) = self.decode_symbol_scored(center_off);
                        // Check left/right timing nudge to track crystal clock drift
                        let left_off = (cur_pos - delta).max(0) as usize;
                        let right_off = (cur_pos + delta).max(0) as usize;
                        let (_, q_left) = self.decode_symbol_scored(left_off);
                        let (_, q_right) = self.decode_symbol_scored(right_off);
                        if q_left > q_center * 1.04 && q_left >= q_right {
                            cur_pos -= delta / 3;
                        } else if q_right > q_center * 1.04 && q_right > q_left {
                            cur_pos += delta / 3;
                        }
                        syms.push(sym);
                        cur_pos += sym_n as isize;
                    }

                    let mut fec_bytes = Vec::with_capacity(total_fec_bytes);
                    for chunk in syms.chunks_exact(syms_per_byte) {
                        let mut val = 0u8;
                        for (s_idx, &sym) in chunk.iter().enumerate() {
                            val |= sym << (s_idx * bps);
                        }
                        fec_bytes.push(val);
                    }

                    if let Some(decoded) = decode_bytes_fec(&fec_bytes) {
                        if decoded.len() == total_raw_bytes {
                            let payload = &decoded[1..1 + payload_len];
                            let got_crc = u16::from_be_bytes([
                                decoded[1 + payload_len],
                                decoded[2 + payload_len],
                            ]);
                            if crc16(payload) == got_crc {
                                self.stats.frames_ok += 1;
                                self.stats.last_event = format!("RX {payload_len}B OK");
                                frames.push(payload.to_vec());
                            } else {
                                self.stats.crc_errors += 1;
                                self.stats.last_event = format!("CRC mismatch ({payload_len}B)");
                            }
                        }
                    } else {
                        self.stats.fec_errors += 1;
                        self.stats.last_event = format!("FEC double-bit error ({payload_len}B)");
                    }

                    self.scan_pos = (cur_pos.max(0) as usize).min(self.buf.len());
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
        let lo = self.config.low_tones();
        let mut sum = 0.0f32;
        let mut count = 0usize;
        for &f in lo {
            sum += goertzel_power(slice, sr, f);
            count += 1;
        }
        if let Some(hi) = self.config.high_tones() {
            for &f in hi {
                sum += goertzel_power(slice, sr, f);
                count += 1;
            }
        }
        let data_avg = sum / (count.max(1) as f32);
        wake_p > 1e-8 && wake_p > data_avg * 2.2
    }

    fn center_slice(&self, offset: usize) -> &[f32] {
        let sym_n = self.config.symbol_samples();
        let guard = (sym_n * 18) / 100;
        let start = (offset + guard).min(self.buf.len());
        let end = (offset + sym_n.saturating_sub(guard)).min(self.buf.len());
        &self.buf[start..end]
    }

    fn align_sync(&self, base: usize) -> Option<usize> {
        let sym_n = self.config.symbol_samples();
        let sync = self.config.sync_pattern();
        let fine_step = (sym_n / 12).max(4);

        let mut best_off = base;
        let mut best_score = f32::MIN;
        let mut best_matches = 0usize;

        let max_search = base + sym_n * 6;
        let mut off = base;
        while off <= max_search {
            if off + sync.len() * sym_n > self.buf.len() {
                break;
            }
            let mut score = 0.0f32;
            let mut matches = 0usize;
            for (i, &expected_sym) in sync.iter().enumerate() {
                let (decoded_sym, quality) = self.decode_symbol_scored(off + i * sym_n);
                if decoded_sym == expected_sym {
                    matches += 1;
                    score += quality;
                }
            }
            if score > best_score {
                best_score = score;
                best_off = off;
                best_matches = matches;
            }
            off += fine_step;
        }

        if best_matches >= sync.len() - 1 && best_score > (sync.len() as f32 * 0.45) {
            Some(best_off)
        } else {
            None
        }
    }

    fn decode_symbol_scored(&self, offset: usize) -> (u8, f32) {
        let slice = self.center_slice(offset);
        if slice.is_empty() {
            return (0, 0.0);
        }
        let sr = self.config.sample_rate;
        let lo_tones = self.config.low_tones();

        let mut best_lo = 0u8;
        let mut best_lo_p = -1.0f32;
        let mut sum_lo = 1e-12f32;
        for (i, &f) in lo_tones.iter().enumerate() {
            let p = goertzel_power(slice, sr, f);
            sum_lo += p;
            if p > best_lo_p {
                best_lo_p = p;
                best_lo = i as u8;
            }
        }
        let q_lo = best_lo_p / sum_lo;

        if let Some(hi_tones) = self.config.high_tones() {
            let mut best_hi = 0u8;
            let mut best_hi_p = -1.0f32;
            let mut sum_hi = 1e-12f32;
            for (i, &f) in hi_tones.iter().enumerate() {
                let p = goertzel_power(slice, sr, f);
                sum_hi += p;
                if p > best_hi_p {
                    best_hi_p = p;
                    best_hi = i as u8;
                }
            }
            let q_hi = best_hi_p / sum_hi;
            (best_lo | (best_hi << 2), 0.5 * (q_lo + q_hi))
        } else {
            (best_lo, q_lo)
        }
    }

    fn decode_byte_at(&self, offset: usize) -> u8 {
        let bps = self.config.bits_per_symbol();
        let syms_per_byte = 8 / bps;
        let sym_n = self.config.symbol_samples();
        let mut val = 0u8;
        for s in 0..syms_per_byte {
            let (sym, _) = self.decode_symbol_scored(offset + s * sym_n);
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
    fn audible_handles_quiet_mic_room_reverb_and_clock_drift() {
        // Simulate a 160-byte Announce transmitted over a quiet mic, with room echoes + 0.25% clock drift!
        let tx_cfg = AcousticConfig::new(48_000.0, AcousticProfile::Audible);
        let rx_cfg = AcousticConfig::new(48_000.0, AcousticProfile::Audible);
        let modulator = AcousticModulator::new(tx_cfg);
        let mut demod = AcousticDemodulator::new(rx_cfg);

        let payload: Vec<u8> = (0..160u8)
            .map(|i| i.wrapping_mul(7).wrapping_add(3))
            .collect();
        let pcm = modulator.modulate(&payload);

        // Apply 0.25% sample-rate drift via linear resampling + 3-tap room reverb + 0.06 gain attenuation
        let drift = 1.0025f32;
        let out_len = ((pcm.len() as f32) / drift) as usize;
        let mut warped = Vec::with_capacity(out_len + 2000);
        for i in 0..out_len {
            let pos = i as f32 * drift;
            let idx = pos.floor() as usize;
            let frac = pos - idx as f32;
            let a = pcm[idx];
            let b = *pcm.get(idx + 1).unwrap_or(&0.0);
            warped.push((a + (b - a) * frac) * 0.06);
        }
        // Add room reverb taps at 12ms (576), 24ms (1152), 36ms (1728)
        let mut echoed = warped.clone();
        for i in 0..echoed.len() {
            if i >= 576 {
                echoed[i] += warped[i - 576] * 0.35;
            }
            if i >= 1152 {
                echoed[i] += warped[i - 1152] * 0.20;
            }
            if i >= 1728 {
                echoed[i] += warped[i - 1728] * 0.10;
            }
        }
        let mut rng = rand::thread_rng();
        let mut stream = vec![0.0f32; 1234];
        stream.extend(echoed);
        stream.extend(vec![0.0f32; 1000]);
        for s in &mut stream {
            *s += rng.gen_range(-0.002f32..0.002f32);
        }

        let mut decoded = Vec::new();
        for chunk in stream.chunks(2048) {
            decoded.extend(demod.feed(chunk));
        }
        assert_eq!(decoded.len(), 1, "stats: {:?}", demod.stats);
        assert_eq!(decoded[0], payload);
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
