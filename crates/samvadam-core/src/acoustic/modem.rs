use super::ecc::{crc16, decode_bytes_fec, encode_bytes_fec, hamming84_decode_nibble};
use super::fast::{self, FastDemodulator};
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;

/// Gray code for 2-bit symbols (an involution: 0↔0, 1↔1, 2↔3, 3↔2) so adjacent 4-FSK
/// tones differ by only one bit.
#[inline]
fn gray2(v: u8) -> u8 {
    v ^ (v >> 1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AcousticProfile {
    /// Dual-bank 4x4 MFSK (4 bits/symbol): Low [1050,1300,1750,2050] + High [2450,2850,3300,3700] Hz,
    /// Wake 780 Hz, 16 ms symbols. Fast, harmonic-safe, and resilient to room reverb.
    #[default]
    Audible,
    /// Four tone groups at once with Reed-Solomon coding, about 3x faster (see `fast.rs`).
    Fast,
    /// Near-ultrasonic Gray-coded 4-FSK (2 bits/symbol) with Reed-Solomon coding:
    /// [16100, 16600, 17100, 17600] Hz (Wake 15500 Hz), 14 ms symbols — within standard
    /// 44.1/48 kHz phone & laptop mic/speaker passbands.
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
        Self::new(48_000.0, AcousticProfile::Audible)
    }
}

impl AcousticConfig {
    pub fn new(sample_rate: f32, profile: AcousticProfile) -> Self {
        let amplitude = match profile {
            AcousticProfile::Audible | AcousticProfile::Fast => 0.55,
            AcousticProfile::Ultrasonic => 0.78,
        };
        Self {
            sample_rate,
            profile,
            amplitude,
        }
    }

    fn wake_freq(&self) -> f32 {
        match self.profile {
            AcousticProfile::Audible | AcousticProfile::Fast => 780.0,
            AcousticProfile::Ultrasonic => 15_500.0,
        }
    }

    fn low_tones(&self) -> &'static [f32] {
        match self.profile {
            AcousticProfile::Audible | AcousticProfile::Fast => &[1050.0, 1300.0, 1750.0, 2050.0],
            AcousticProfile::Ultrasonic => &[16_100.0, 16_600.0, 17_100.0, 17_600.0],
        }
    }

    fn high_tones(&self) -> Option<&'static [f32]> {
        match self.profile {
            AcousticProfile::Audible | AcousticProfile::Fast => {
                Some(&[2450.0, 2850.0, 3300.0, 3700.0])
            }
            AcousticProfile::Ultrasonic => None,
        }
    }

    fn bits_per_symbol(&self) -> usize {
        match self.profile {
            AcousticProfile::Audible | AcousticProfile::Fast => 4,
            AcousticProfile::Ultrasonic => 2,
        }
    }

    fn symbol_samples(&self) -> usize {
        let ms = match self.profile {
            AcousticProfile::Audible | AcousticProfile::Fast => 16.0,
            AcousticProfile::Ultrasonic => 14.0,
        };
        ((self.sample_rate * ms) / 1000.0).round() as usize
    }

    fn wake_symbols(&self) -> usize {
        6
    }

    /// Balanced sync pattern exercising every tone twice so the receiver can calibrate channel tilt.
    fn sync_pattern(&self) -> &'static [u8] {
        match self.profile {
            // Each nibble is `lo | (hi << 2)`; every lo in 0..4 and hi in 0..4 appears 2x
            AcousticProfile::Audible | AcousticProfile::Fast => {
                &[0x0, 0xF, 0x9, 0x6, 0xC, 0x3, 0x5, 0xA]
            }
            // 2-bit symbols 0..4 each appear 2x (distinct from legacy Hamming framing)
            AcousticProfile::Ultrasonic => &[0, 3, 2, 1, 3, 0, 1, 2],
        }
    }
}

/// Goertzel power at target frequency `freq` over `samples`.
pub(super) fn goertzel_power(samples: &[f32], sample_rate: f32, freq: f32) -> f32 {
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
        if self.config.profile == AcousticProfile::Fast {
            return super::fast::modulate(self.config.sample_rate, data);
        }
        let is_ult = self.config.profile == AcousticProfile::Ultrasonic;
        let len = data.len().min(fast::MAX_PAYLOAD);
        let payload = &data[..len];

        let wire_bytes = if is_ult {
            let mut v = Vec::with_capacity(fast::HEADER_SYMBOLS + fast::body_symbols(len));
            v.extend_from_slice(&fast::encode_header(len as u8));
            v.extend(fast::encode_body(payload));
            v
        } else {
            let crc = crc16(payload);
            let mut frame = Vec::with_capacity(1 + len + 2);
            frame.push(len as u8);
            frame.extend_from_slice(payload);
            frame.extend_from_slice(&crc.to_be_bytes());
            encode_bytes_fec(&frame)
        };
        let bps = self.config.bits_per_symbol();
        let mask = (1u8 << bps) - 1;
        let syms_per_byte = 8 / bps;

        let mut symbols =
            Vec::with_capacity(self.config.sync_pattern().len() + wire_bytes.len() * syms_per_byte);
        symbols.extend_from_slice(self.config.sync_pattern());
        for byte in wire_bytes {
            for s in 0..syms_per_byte {
                let sym = (byte >> (s * bps)) & mask;
                symbols.push(if is_ult { gray2(sym) } else { sym });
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

#[derive(Clone, Copy)]
struct ToneEq {
    lo: [f32; 4],
    hi: [f32; 4],
}

impl Default for ToneEq {
    fn default() -> Self {
        Self {
            lo: [1.0; 4],
            hi: [1.0; 4],
        }
    }
}

enum DemodState {
    WaitWake {
        consecutive_hits: usize,
    },
    WaitWakeEnd {
        steps_in_wake: usize,
    },
    CollectFrame {
        start_offset: usize,
    },
    CollectBody {
        data_start: usize,
        payload_len: usize,
        eq: ToneEq,
    },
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

    /// True while a transmission from someone else is being received.
    pub fn is_receiving(&self) -> bool {
        match self.state {
            DemodState::WaitWake { .. } => false,
            DemodState::WaitWakeEnd { steps_in_wake } => steps_in_wake <= 24,
            DemodState::CollectFrame { .. } | DemodState::CollectBody { .. } => true,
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
                    if self.is_wake_present(slice) {
                        self.scan_pos += step;
                        if steps_in_wake < 45 {
                            self.state = DemodState::WaitWakeEnd {
                                steps_in_wake: steps_in_wake + 1,
                            };
                        } else if steps_in_wake == 45 {
                            // Continuous tone/hum/whine rather than a finite wake burst.
                            self.stats.last_event = "Ignored steady tone".into();
                            self.state = DemodState::WaitWakeEnd { steps_in_wake: 46 };
                        }
                    } else if steps_in_wake >= 45 {
                        self.state = DemodState::WaitWake {
                            consecutive_hits: 0,
                        };
                    } else {
                        let search_start = self.scan_pos.saturating_sub(sym_n * 2);
                        self.state = DemodState::CollectFrame {
                            start_offset: search_start,
                        };
                    }
                }
                DemodState::CollectFrame { start_offset } => {
                    let is_ult = self.config.profile == AcousticProfile::Ultrasonic;
                    let sync_len = self.config.sync_pattern().len();
                    let bps = self.config.bits_per_symbol();
                    let syms_per_byte = 8 / bps;
                    let header_bytes = if is_ult { fast::HEADER_SYMBOLS } else { 2 };
                    // Wait until the entire sync search window (6 symbols) plus sync and header bytes fit.
                    let min_samples = start_offset
                        + (6 + sync_len + syms_per_byte * header_bytes) * sym_n
                        + sym_n / 2;
                    if self.buf.len() < min_samples {
                        break;
                    }

                    let Some((aligned, eq)) = self.align_sync(start_offset) else {
                        self.scan_pos = start_offset + sym_n * 2;
                        self.stats.last_event = "Wake without sync".into();
                        self.state = DemodState::WaitWake {
                            consecutive_hits: 0,
                        };
                        continue;
                    };

                    self.stats.sync_hits += 1;
                    let data_start = aligned + sync_len * sym_n;
                    let payload_len = if is_ult {
                        let mut hdr = [0u8; fast::HEADER_SYMBOLS];
                        for (i, slot) in hdr.iter_mut().enumerate() {
                            *slot =
                                self.decode_byte_at(data_start + i * syms_per_byte * sym_n, &eq);
                        }
                        match fast::decode_header(&hdr) {
                            Some(len) => len,
                            None => {
                                self.stats.fec_errors += 1;
                                self.stats.last_event = "Header FEC error".into();
                                self.scan_pos = data_start + sym_n;
                                self.state = DemodState::WaitWake {
                                    consecutive_hits: 0,
                                };
                                continue;
                            }
                        }
                    } else {
                        let b0 = self.decode_byte_at(data_start, &eq);
                        let b1 = self.decode_byte_at(data_start + syms_per_byte * sym_n, &eq);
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
                        let len = (lo | (hi << 4)) as usize;
                        if len == 0 || len > fast::MAX_PAYLOAD {
                            self.stats.fec_errors += 1;
                            self.stats.last_event = format!("Invalid len {len}");
                            self.scan_pos = data_start + sym_n;
                            self.state = DemodState::WaitWake {
                                consecutive_hits: 0,
                            };
                            continue;
                        }
                        len
                    };

                    self.scan_pos = data_start;
                    self.state = DemodState::CollectBody {
                        data_start,
                        payload_len,
                        eq,
                    };
                }
                DemodState::CollectBody {
                    data_start,
                    payload_len,
                    eq,
                } => {
                    let is_ult = self.config.profile == AcousticProfile::Ultrasonic;
                    let bps = self.config.bits_per_symbol();
                    let syms_per_byte = 8 / bps;
                    let total_raw_bytes = 1 + payload_len + 2;
                    let total_wire_bytes = if is_ult {
                        fast::HEADER_SYMBOLS + fast::body_symbols(payload_len)
                    } else {
                        total_raw_bytes * 2
                    };
                    let total_data_syms = total_wire_bytes * syms_per_byte;
                    let margin = sym_n / 2;
                    let frame_end_needed = data_start + total_data_syms * sym_n + margin;
                    if self.buf.len() < frame_end_needed {
                        break;
                    }

                    // Decode all symbols with damped symbol-clock PLL tracking + per-tone equalization
                    let mut syms = Vec::with_capacity(total_data_syms);
                    let mut quals = Vec::with_capacity(total_data_syms);
                    let mut cur_pos = data_start as isize;
                    let delta = (sym_n / 12).max(2) as isize;
                    for _ in 0..total_data_syms {
                        let center_off = cur_pos.max(0) as usize;
                        let (raw_sym, q_center) = self.decode_symbol_scored(center_off, &eq);
                        let left_off = (cur_pos - delta).max(0) as usize;
                        let right_off = (cur_pos + delta).max(0) as usize;
                        let (_, q_left) = self.decode_symbol_scored(left_off, &eq);
                        let (_, q_right) = self.decode_symbol_scored(right_off, &eq);
                        if q_left > q_center * 1.04 && q_left >= q_right {
                            cur_pos -= delta / 3;
                        } else if q_right > q_center * 1.04 && q_right > q_left {
                            cur_pos += delta / 3;
                        }
                        syms.push(if is_ult { gray2(raw_sym) } else { raw_sym });
                        quals.push(q_center);
                        cur_pos += sym_n as isize;
                    }

                    if is_ult {
                        let body_cap = total_wire_bytes - fast::HEADER_SYMBOLS;
                        let mut body_bytes = Vec::with_capacity(body_cap);
                        let mut body_qual = Vec::with_capacity(body_cap);
                        for (sym_chunk, q_chunk) in syms
                            .chunks_exact(syms_per_byte)
                            .zip(quals.chunks_exact(syms_per_byte))
                            .skip(fast::HEADER_SYMBOLS)
                        {
                            let mut val = 0u8;
                            let mut min_q = 1.0f32;
                            for (s_idx, (&sym, &q)) in sym_chunk.iter().zip(q_chunk).enumerate() {
                                val |= sym << (s_idx * bps);
                                min_q = min_q.min(q);
                            }
                            body_bytes.push(val);
                            body_qual.push(min_q);
                        }
                        if let Some(payload) = fast::decode_body(payload_len, &body_bytes, &body_qual)
                        {
                            self.stats.frames_ok += 1;
                            self.stats.last_event = format!("RX {payload_len}B OK");
                            frames.push(payload);
                        } else {
                            let min_q = body_qual.iter().copied().fold(1.0f32, f32::min);
                            let avg_q = if body_qual.is_empty() {
                                0.0
                            } else {
                                body_qual.iter().sum::<f32>() / body_qual.len() as f32
                            };
                            self.stats.crc_errors += 1;
                            self.stats.last_event = format!(
                                "RS failed ({payload_len}B, min_q={min_q:.2}, avg_q={avg_q:.2})"
                            );
                        }
                    } else {
                        let mut fec_bytes = Vec::with_capacity(total_wire_bytes);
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
                                    self.stats.last_event =
                                        format!("CRC mismatch ({payload_len}B)");
                                }
                            }
                        } else {
                            let bad = fec_bytes
                                .iter()
                                .filter(|&&b| hamming84_decode_nibble(b).1)
                                .count();
                            self.stats.fec_errors += 1;
                            self.stats.last_event = format!(
                                "FEC err ({payload_len}B: {bad}/{} nibbles)",
                                fec_bytes.len()
                            );
                        }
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
            DemodState::CollectBody { data_start, .. } => {
                data_start.saturating_sub(sym_n).min(self.scan_pos)
            }
            _ => self.scan_pos,
        };
        if keep_from > 4096 {
            self.buf.drain(0..keep_from);
            self.scan_pos = self.scan_pos.saturating_sub(keep_from);
            match &mut self.state {
                DemodState::CollectFrame { start_offset } => {
                    *start_offset = start_offset.saturating_sub(keep_from);
                }
                DemodState::CollectBody { data_start, .. } => {
                    *data_start = data_start.saturating_sub(keep_from);
                }
                _ => {}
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
        let mean_sq = slice.iter().map(|s| s * s).sum::<f32>() / slice.len().max(1) as f32;
        let (floor, ratio, energy_share) = match self.config.profile {
            AcousticProfile::Audible | AcousticProfile::Fast => (1e-7, 2.5, 0.01),
            AcousticProfile::Ultrasonic => (2e-7, 3.0, 0.01),
        };
        wake_p > floor && wake_p > data_avg * ratio && wake_p > mean_sq * energy_share
    }

    fn center_slice(&self, offset: usize) -> &[f32] {
        let sym_n = self.config.symbol_samples();
        let guard = (sym_n * 18) / 100;
        let start = (offset + guard).min(self.buf.len());
        let end = (offset + sym_n.saturating_sub(guard)).min(self.buf.len());
        &self.buf[start..end]
    }

    fn align_sync(&self, base: usize) -> Option<(usize, ToneEq)> {
        let sym_n = self.config.symbol_samples();
        let sync = self.config.sync_pattern();
        let fine_step = (sym_n / 12).max(4);
        let default_eq = ToneEq::default();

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
                let (decoded_sym, quality) =
                    self.decode_symbol_scored(off + i * sym_n, &default_eq);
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

        let (min_matches, min_score) = match self.config.profile {
            AcousticProfile::Ultrasonic => (sync.len() - 1, sync.len() as f32 * 0.55),
            AcousticProfile::Audible | AcousticProfile::Fast => {
                (sync.len() - 2, sync.len() as f32 * 0.40)
            }
        };
        if best_matches >= min_matches && best_score > min_score {
            let eq = self.measure_tone_eq(best_off);
            Some((best_off, eq))
        } else {
            None
        }
    }

    fn measure_tone_eq(&self, sync_start: usize) -> ToneEq {
        let sym_n = self.config.symbol_samples();
        let sync = self.config.sync_pattern();
        let sr = self.config.sample_rate;
        let lo_tones = self.config.low_tones();
        let hi_tones = self.config.high_tones();

        let mut lo_sum = [0.0f32; 4];
        let mut lo_cnt = [0u32; 4];
        let mut hi_sum = [0.0f32; 4];
        let mut hi_cnt = [0u32; 4];

        for (i, &expected_sym) in sync.iter().enumerate() {
            let slice = self.center_slice(sync_start + i * sym_n);
            if slice.is_empty() {
                continue;
            }
            let lo_idx = (expected_sym & 0x03) as usize;
            lo_sum[lo_idx] += goertzel_power(slice, sr, lo_tones[lo_idx]);
            lo_cnt[lo_idx] += 1;

            if let Some(hi) = hi_tones {
                let hi_idx = ((expected_sym >> 2) & 0x03) as usize;
                hi_sum[hi_idx] += goertzel_power(slice, sr, hi[hi_idx]);
                hi_cnt[hi_idx] += 1;
            }
        }

        let compute_weights = |sums: [f32; 4], cnts: [u32; 4]| -> [f32; 4] {
            let mut avgs = [0.0f32; 4];
            let mut total = 0.0f32;
            let mut active = 0usize;
            for k in 0..4 {
                if cnts[k] > 0 {
                    avgs[k] = sums[k] / cnts[k] as f32;
                    total += avgs[k];
                    active += 1;
                }
            }
            let mean = if active > 0 {
                total / active as f32
            } else {
                0.0
            };
            let mut weights = [1.0f32; 4];
            if mean > 1e-12 {
                for k in 0..4 {
                    if avgs[k] > mean * 0.05 {
                        weights[k] = (mean / avgs[k]).clamp(0.25, 4.0);
                    }
                }
            }
            weights
        };

        ToneEq {
            lo: compute_weights(lo_sum, lo_cnt),
            hi: if hi_tones.is_some() {
                compute_weights(hi_sum, hi_cnt)
            } else {
                [1.0; 4]
            },
        }
    }

    fn decode_symbol_scored(&self, offset: usize, eq: &ToneEq) -> (u8, f32) {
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
            let p = goertzel_power(slice, sr, f) * eq.lo[i];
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
                let p = goertzel_power(slice, sr, f) * eq.hi[i];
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

    fn decode_byte_at(&self, offset: usize, eq: &ToneEq) -> u8 {
        let is_ult = self.config.profile == AcousticProfile::Ultrasonic;
        let bps = self.config.bits_per_symbol();
        let syms_per_byte = 8 / bps;
        let sym_n = self.config.symbol_samples();
        let mut val = 0u8;
        for s in 0..syms_per_byte {
            let (raw, _) = self.decode_symbol_scored(offset + s * sym_n, eq);
            let sym = if is_ult { gray2(raw) } else { raw };
            val |= sym << (s * bps);
        }
        val
    }
}

/// Concurrent receiver listening for BOTH Audible and Ultrasonic frames so RX works regardless of TX profile.
pub struct DualAcousticDemodulator {
    pub audible: AcousticDemodulator,
    pub ultrasonic: AcousticDemodulator,
    pub fast: FastDemodulator,
    pub last_signal_level: f32,
}

impl DualAcousticDemodulator {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            audible: AcousticDemodulator::new(AcousticConfig::new(
                sample_rate,
                AcousticProfile::Audible,
            )),
            ultrasonic: AcousticDemodulator::new(AcousticConfig::new(
                sample_rate,
                AcousticProfile::Ultrasonic,
            )),
            fast: FastDemodulator::new(sample_rate),
            last_signal_level: 0.0,
        }
    }

    pub fn is_receiving(&self) -> bool {
        self.audible.is_receiving() || self.ultrasonic.is_receiving() || self.fast.is_receiving()
    }

    pub fn reset(&mut self) {
        self.audible.reset();
        self.ultrasonic.reset();
        self.fast.reset();
    }

    pub fn feed(&mut self, samples: &[f32]) -> Vec<Vec<u8>> {
        let mut frames = self.audible.feed(samples);
        if !frames.is_empty() {
            self.ultrasonic.reset();
            self.fast.reset();
        }
        let ult = self.ultrasonic.feed(samples);
        if !ult.is_empty() {
            self.audible.reset();
            self.fast.reset();
            frames.extend(ult);
        }
        let fast = self.fast.feed(samples);
        if !fast.is_empty() {
            self.audible.reset();
            self.ultrasonic.reset();
            frames.extend(fast);
        }
        self.last_signal_level = self.audible.last_signal_level;
        frames
    }

    pub fn stats_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        for (name, s) in [
            ("FAST", &self.fast.stats),
            ("AUD", &self.audible.stats),
            ("ULT", &self.ultrasonic.stats),
        ] {
            let errors = s.crc_errors + s.fec_errors;
            if s.wake_hits + s.sync_hits + s.frames_ok + errors > 0 {
                parts.push(format!(
                    "{name} W:{} S:{} OK:{} E:{errors} ({})",
                    s.wake_hits, s.sync_hits, s.frames_ok, s.last_event
                ));
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(parts.join(" | "))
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
        let tx_cfg = AcousticConfig::new(48_000.0, AcousticProfile::Audible);
        let rx_cfg = AcousticConfig::new(48_000.0, AcousticProfile::Audible);
        let modulator = AcousticModulator::new(tx_cfg);
        let mut demod = AcousticDemodulator::new(rx_cfg);

        let payload: Vec<u8> = (0..160u8)
            .map(|i| i.wrapping_mul(7).wrapping_add(3))
            .collect();
        let pcm = modulator.modulate(&payload);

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
    fn ultrasonic_and_dual_demod_handle_quiet_rolloff_and_drift() {
        let tx_cfg = AcousticConfig::new(48_000.0, AcousticProfile::Ultrasonic);
        let modulator = AcousticModulator::new(tx_cfg);
        let mut dual = DualAcousticDemodulator::new(48_000.0);

        let payload: Vec<u8> = (0..160u8)
            .map(|i| i.wrapping_mul(11).wrapping_add(5))
            .collect();
        let pcm = modulator.modulate(&payload);

        // Apply 0.04x quiet mic + 1st-order low-pass rolloff + 0.2% clock drift
        let drift = 1.002f32;
        let out_len = ((pcm.len() as f32) / drift) as usize;
        let mut stream = vec![0.0f32; 900];
        let mut prev = 0.0f32;
        for i in 0..out_len {
            let pos = i as f32 * drift;
            let idx = pos.floor() as usize;
            let frac = pos - idx as f32;
            let s = pcm[idx] + (*pcm.get(idx + 1).unwrap_or(&0.0) - pcm[idx]) * frac;
            // Strong HF attenuation / smoothing simulation
            prev = 0.65 * prev + 0.35 * (s * 0.04);
            stream.push(prev);
        }
        stream.extend(vec![0.0f32; 800]);

        let mut decoded = Vec::new();
        for chunk in stream.chunks(1024) {
            decoded.extend(dual.feed(chunk));
        }
        assert_eq!(decoded.len(), 1, "ult stats: {:?}", dual.ultrasonic.stats);
        assert_eq!(dual.ultrasonic.stats.sync_hits, 1);
        assert_eq!(decoded[0], payload);
    }

    #[test]
    fn noise_and_steady_whine_do_not_hold_channel_busy() {
        let mut x = 99u32;
        let noise: Vec<f32> = (0..48_000 * 6)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                ((x as f32 / u32::MAX as f32) * 2.0 - 1.0) * 0.005
            })
            .collect();
        let mut dual = DualAcousticDemodulator::new(48_000.0);
        for chunk in noise.chunks(1024) {
            assert!(dual.feed(chunk).is_empty());
            assert!(
                !dual.is_receiving(),
                "noise falsely held channel busy: {:?}",
                dual.stats_summary()
            );
        }

        // Steady 15.5 kHz coil whine (even strong enough to pass the power floor) must be ignored.
        let whine: Vec<f32> = (0..48_000 * 6)
            .map(|i| 0.01 * (2.0 * PI * 15_500.0 * i as f32 / 48_000.0).sin())
            .collect();
        let mut dual = DualAcousticDemodulator::new(48_000.0);
        let mut busy_chunks = 0usize;
        for chunk in whine.chunks(1024) {
            assert!(dual.feed(chunk).is_empty());
            if dual.is_receiving() {
                busy_chunks += 1;
            }
        }
        assert!(
            busy_chunks < 20,
            "steady 15.5kHz tone held channel busy for {busy_chunks} chunks: {:?}",
            dual.stats_summary()
        );
        assert_eq!(dual.ultrasonic.stats.sync_hits, 0);
    }

    #[test]
    fn fast_profile_does_not_leave_sibling_demodulators_busy() {
        let tx = AcousticModulator::new(AcousticConfig::new(48_000.0, AcousticProfile::Fast));
        let mut dual = DualAcousticDemodulator::new(48_000.0);
        let payload = b"hello public mesh over fast sound!";
        let mut stream = vec![0.0f32; 2000];
        stream.extend(tx.modulate(payload));
        stream.extend(vec![0.0f32; 4000]);

        let mut decoded = Vec::new();
        for chunk in stream.chunks(1024) {
            decoded.extend(dual.feed(chunk));
        }
        assert_eq!(decoded, vec![payload.to_vec()]);
        assert!(!dual.is_receiving(), "stats: {:?}", dual.stats_summary());
        assert_eq!(dual.ultrasonic.stats.sync_hits, 0);
        assert_eq!(dual.audible.stats.sync_hits, 0);
    }

    #[test]
    fn ultrasonic_sync_uses_every_tone_twice() {
        let cfg = AcousticConfig::new(48_000.0, AcousticProfile::Ultrasonic);
        let sync = cfg.sync_pattern();
        assert_eq!(sync.len(), 8);
        for tone in 0..4u8 {
            assert_eq!(
                sync.iter().filter(|&&s| s == tone).count(),
                2,
                "tone {tone} count in {sync:?}"
            );
        }
    }

    #[test]
    fn ultrasonic_recovers_from_burst_dropout_and_rolloff() {
        let tx_cfg = AcousticConfig::new(48_000.0, AcousticProfile::Ultrasonic);
        let sym_n = tx_cfg.symbol_samples();
        let modulator = AcousticModulator::new(tx_cfg);
        let mut dual = DualAcousticDemodulator::new(48_000.0);

        let payload: Vec<u8> = (0..158u8)
            .map(|i| i.wrapping_mul(13).wrapping_add(7))
            .collect();
        let mut pcm = modulator.modulate(&payload);

        // Simulate a continuous ~30-symbol dropout (~420 ms) mid-frame: impossible for legacy
        // Hamming(8,4) but recoverable via RS + interleaving + soft erasures.
        let drop_start = (2 + 6 + 8 + 24 + 120) * sym_n;
        let drop_end = drop_start + 30 * sym_n;
        for s in &mut pcm[drop_start..drop_end] {
            *s = 0.0;
        }

        // Apply quiet 0.04x mic, 1st-order HF low-pass rolloff, and 0.25% clock drift.
        let drift = 1.0025f32;
        let out_len = ((pcm.len() as f32) / drift) as usize;
        let mut stream = vec![0.0f32; 900];
        let mut prev = 0.0f32;
        for i in 0..out_len {
            let pos = i as f32 * drift;
            let idx = pos.floor() as usize;
            let frac = pos - idx as f32;
            let s = pcm[idx] + (*pcm.get(idx + 1).unwrap_or(&0.0) - pcm[idx]) * frac;
            prev = 0.65 * prev + 0.35 * (s * 0.04);
            stream.push(prev);
        }
        stream.extend(vec![0.0f32; 800]);

        let mut decoded = Vec::new();
        for chunk in stream.chunks(1024) {
            decoded.extend(dual.feed(chunk));
        }
        assert_eq!(decoded.len(), 1, "ult stats: {:?}", dual.ultrasonic.stats);
        assert_eq!(dual.ultrasonic.stats.sync_hits, 1);
        assert_eq!(decoded[0], payload);
    }
}
