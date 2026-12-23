//! Fast audible profile: four tone groups at once (one byte per symbol) with Reed-Solomon
//! error correction. About three times faster than the 4x4 audible profile.

use super::ecc::{crc16, hamming84_decode_nibble, hamming84_encode_nibble};
use super::modem::{goertzel_power, AcousticStats};
use super::rs;
use std::f32::consts::PI;

const TONES: [[f32; 4]; 4] = [
    [1000.0, 1250.0, 1500.0, 1750.0],
    [2050.0, 2300.0, 2550.0, 2800.0],
    [3100.0, 3400.0, 3700.0, 4000.0],
    [4300.0, 4600.0, 4900.0, 5200.0],
];
const WAKE_HZ: f32 = 5700.0;
const SYMBOL_MS: f32 = 16.0;
const AMPLITUDE: f32 = 0.8;
const WAKE_SYMBOLS: usize = 6;
/// Every tone of every group appears twice, so the receiver can measure how loud each one arrives.
const SYNC: [u8; 8] = [0x1B, 0xC6, 0x6C, 0xB1, 0xE4, 0x39, 0x93, 0x4E];
/// The length byte is sent as two Hamming codewords, three times over.
pub(super) const HEADER_SYMBOLS: usize = 6;
pub(super) const MAX_PAYLOAD: usize = 240;
const MAX_BLOCK_DATA: usize = 120;

fn symbol_samples(sample_rate: f32) -> usize {
    (sample_rate * SYMBOL_MS / 1000.0).round() as usize
}

pub(super) fn encode_header(len: u8) -> [u8; HEADER_SYMBOLS] {
    let lo = hamming84_encode_nibble(len & 0x0F);
    let hi = hamming84_encode_nibble(len >> 4);
    [lo, hi, lo, hi, lo, hi]
}

/// Data bytes of each Reed-Solomon block and the parity bytes added to every block.
fn block_layout(total: usize) -> (Vec<usize>, usize) {
    let blocks = total.div_ceil(MAX_BLOCK_DATA).max(1);
    let sizes: Vec<usize> = (0..blocks)
        .map(|i| total / blocks + usize::from(i < total % blocks))
        .collect();
    let parity = if sizes[0] <= 60 { 20 } else { 28 };
    (sizes, parity)
}

pub(super) fn encode_body(payload: &[u8]) -> Vec<u8> {
    let mut data = payload.to_vec();
    data.extend_from_slice(&crc16(payload).to_be_bytes());
    let (sizes, parity) = block_layout(data.len());
    let mut rest = &data[..];
    let mut blocks = Vec::new();
    for size in sizes {
        let (head, tail) = rest.split_at(size);
        blocks.push(rs::encode(head, parity));
        rest = tail;
    }
    // Interleave, so a short burst of noise is shared between the blocks.
    let longest = blocks.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = Vec::with_capacity(blocks.iter().map(Vec::len).sum());
    for i in 0..longest {
        out.extend(blocks.iter().filter_map(|b| b.get(i)));
    }
    out
}

pub(super) fn body_symbols(payload_len: usize) -> usize {
    let (sizes, parity) = block_layout(payload_len + 2);
    payload_len + 2 + sizes.len() * parity
}

/// `quality` is how clearly each byte was heard. If plain decoding fails, the least clear bytes
/// are treated as missing, which Reed-Solomon can repair at half the cost of an unknown error.
pub(super) fn decode_body(payload_len: usize, bytes: &[u8], quality: &[f32]) -> Option<Vec<u8>> {
    let (sizes, parity) = block_layout(payload_len + 2);
    let mut blocks: Vec<Vec<(u8, f32)>> = vec![Vec::new(); sizes.len()];
    let mut it = bytes.iter().copied().zip(quality.iter().copied());
    for i in 0..sizes[0] + parity {
        for (b, size) in sizes.iter().enumerate() {
            if i < size + parity {
                blocks[b].push(it.next()?);
            }
        }
    }
    let mut data = Vec::with_capacity(payload_len + 2);
    for (block, size) in blocks.iter().zip(&sizes) {
        let raw: Vec<u8> = block.iter().map(|(b, _)| *b).collect();
        let mut weakest: Vec<usize> = (0..raw.len()).collect();
        weakest.sort_by(|a, b| block[*a].1.total_cmp(&block[*b].1));
        let fixed = [0, parity / 4, parity / 2, parity * 3 / 4]
            .iter()
            .find_map(|n| {
                let mut attempt = raw.clone();
                rs::correct(&mut attempt, parity, &weakest[..*n]).then_some(attempt)
            })?;
        data.extend_from_slice(&fixed[..*size]);
    }
    let (payload, crc) = data.split_at(payload_len);
    (crc16(payload).to_be_bytes() == crc).then(|| payload.to_vec())
}

pub fn modulate(sample_rate: f32, data: &[u8]) -> Vec<f32> {
    let payload = &data[..data.len().min(MAX_PAYLOAD)];
    let len = payload.len() as u8;
    let mut symbols = SYNC.to_vec();
    symbols.extend_from_slice(&encode_header(len));
    symbols.extend(encode_body(payload));

    let n = symbol_samples(sample_rate);
    let ramp = (n / 4).max(8);
    let fade = |i: usize, total: usize| {
        let edge = i.min(total - i);
        if edge < ramp {
            0.5 * (1.0 - (PI * edge as f32 / ramp as f32).cos())
        } else {
            1.0
        }
    };
    let wake_n = WAKE_SYMBOLS * n;
    let data_n = symbols.len() * n;
    let mut out = vec![0.0f32; n * 2];
    let step = 2.0 * PI * WAKE_HZ / sample_rate;
    out.extend((0..wake_n).map(|i| fade(i, wake_n) * 0.5 * (step * i as f32 % (2.0 * PI)).sin()));
    // Different starting phases keep the four tones from peaking together.
    let mut phase = [0.0f32, 1.1, 2.9, 4.4];
    for i in 0..data_n {
        let sym = symbols[i / n];
        let mut s = 0.0;
        for (g, ph) in phase.iter_mut().enumerate() {
            s += ph.sin();
            let tone = TONES[g][(sym >> (2 * g) & 3) as usize];
            *ph = (*ph + 2.0 * PI * tone / sample_rate) % (2.0 * PI);
        }
        out.push(fade(i, data_n) * AMPLITUDE * 0.25 * s);
    }
    out.extend(vec![0.0; n * 3]);
    out
}

enum State {
    WaitWake {
        hits: usize,
    },
    WaitWakeEnd {
        steps: usize,
    },
    Collect {
        start: usize,
    },
    Body {
        at: usize,
        len: usize,
        weights: Weights,
    },
}

type Weights = [[f32; 4]; 4];

pub struct FastDemodulator {
    sample_rate: f32,
    buf: Vec<f32>,
    pos: usize,
    state: State,
    pub stats: AcousticStats,
}

impl FastDemodulator {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            sample_rate,
            buf: Vec::new(),
            pos: 0,
            state: State::WaitWake { hits: 0 },
            stats: AcousticStats::default(),
        }
    }

    pub fn is_receiving(&self) -> bool {
        match self.state {
            State::WaitWake { .. } => false,
            State::WaitWakeEnd { steps } => steps <= 24,
            State::Collect { .. } | State::Body { .. } => true,
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.restart(0);
    }

    fn restart(&mut self, pos: usize) {
        self.pos = pos;
        self.state = State::WaitWake { hits: 0 };
    }

    pub fn feed(&mut self, samples: &[f32]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(samples);
        let n = symbol_samples(self.sample_rate);
        let step = (n / 4).max(16);
        let mut frames = Vec::new();
        loop {
            match self.state {
                State::WaitWake { hits } => {
                    if self.pos + n > self.buf.len() {
                        break;
                    }
                    let hits = if self.hears_wake() { hits + 1 } else { 0 };
                    self.pos += step;
                    self.state = if hits >= 4 {
                        self.stats.wake_hits += 1;
                        self.stats.last_event = "Wake tone detected".into();
                        State::WaitWakeEnd { steps: hits }
                    } else {
                        State::WaitWake { hits }
                    };
                }
                State::WaitWakeEnd { steps } => {
                    if self.pos + n > self.buf.len() {
                        break;
                    }
                    if self.hears_wake() {
                        self.pos += step;
                        if steps < 45 {
                            self.state = State::WaitWakeEnd { steps: steps + 1 };
                        } else if steps == 45 {
                            self.stats.last_event = "Ignored steady tone".into();
                            self.state = State::WaitWakeEnd { steps: 46 };
                        }
                    } else if steps >= 45 {
                        self.restart(self.pos);
                    } else {
                        self.state = State::Collect {
                            start: self.pos.saturating_sub(n * 2),
                        };
                    }
                }
                State::Collect { start } => {
                    if self.buf.len() < start + (SYNC.len() + HEADER_SYMBOLS + 7) * n {
                        break;
                    }
                    let Some((sync_at, weights)) = self.align(start, n) else {
                        self.stats.last_event = "Wake without sync".into();
                        self.restart(start + n * 2);
                        continue;
                    };
                    let body_at = sync_at + SYNC.len() * n;
                    let (header, _, body_at) =
                        self.read_symbols(body_at, HEADER_SYMBOLS, n, &weights);
                    let Some(len) = decode_header(&header) else {
                        self.stats.fec_errors += 1;
                        self.stats.last_event = "Header error".into();
                        self.restart(body_at);
                        continue;
                    };
                    self.stats.sync_hits += 1;
                    self.state = State::Body {
                        at: body_at,
                        len,
                        weights,
                    };
                }
                State::Body { at, len, weights } => {
                    let count = body_symbols(len);
                    // Room for clock drift: up to 1 % of the frame, plus one symbol.
                    if self.buf.len() < at + count * n + count * n / 100 + n {
                        break;
                    }
                    let (bytes, quality, end) = self.read_symbols(at, count, n, &weights);
                    match decode_body(len, &bytes, &quality) {
                        Some(payload) => {
                            self.stats.frames_ok += 1;
                            self.stats.last_event = format!("RX {len}B OK");
                            frames.push(payload);
                        }
                        None => {
                            self.stats.crc_errors += 1;
                            self.stats.last_event = format!("Too much noise ({len}B)");
                        }
                    }
                    self.restart(end.min(self.buf.len()));
                }
            }
        }
        let keep = match self.state {
            State::Collect { start } => start.min(self.pos),
            // read_symbols looks slightly before the symbol.
            State::Body { at, .. } => at.saturating_sub(n),
            _ => self.pos,
        };
        if keep > 4096 {
            self.buf.drain(..keep);
            self.pos = self.pos.saturating_sub(keep);
            match &mut self.state {
                State::Collect { start } => *start -= keep,
                State::Body { at, .. } => *at -= keep,
                _ => {}
            }
        }
        frames
    }

    fn hears_wake(&self) -> bool {
        let slice = &self.buf[self.pos..self.pos + symbol_samples(self.sample_rate)];
        let wake = goertzel_power(slice, self.sample_rate, WAKE_HZ);
        let sum: f32 = TONES
            .iter()
            .flatten()
            .map(|f| goertzel_power(slice, self.sample_rate, *f))
            .sum();
        let mean_sq = slice.iter().map(|s| s * s).sum::<f32>() / slice.len().max(1) as f32;
        wake > 1e-7 && wake > sum / 16.0 * 3.0 && wake > mean_sq * 0.01
    }

    /// Tone powers of the symbol at `at`, skipping its edges where the previous echo is loudest.
    fn powers(&self, at: usize, n: usize) -> Weights {
        let start = (at + n / 4).min(self.buf.len());
        let end = (at + n - n / 12).min(self.buf.len());
        TONES.map(|group| group.map(|f| goertzel_power(&self.buf[start..end], self.sample_rate, f)))
    }

    fn read_symbol(&self, at: usize, n: usize, weights: &Weights) -> (u8, f32, f32) {
        let powers = self.powers(at, n);
        let (mut sym, mut worst, mut total) = (0u8, 1.0f32, 0.0f32);
        for g in 0..4 {
            let p: [f32; 4] = std::array::from_fn(|t| powers[g][t] * weights[g][t]);
            let best = (0..4).max_by(|a, b| p[*a].total_cmp(&p[*b])).unwrap_or(0);
            let share = p[best] / (p.iter().sum::<f32>() + 1e-12);
            sym |= (best as u8) << (2 * g);
            worst = worst.min(share);
            total += share;
        }
        (sym, worst, total)
    }

    fn align(&self, start: usize, n: usize) -> Option<(usize, Weights)> {
        let flat = [[1.0f32; 4]; 4];
        let mut best = (0.0f32, 0u32, start);
        for at in (start..start + n * 6).step_by((n / 24).max(4)) {
            let (mut score, mut hits) = (0.0f32, 0u32);
            for (i, want) in SYNC.iter().enumerate() {
                let powers = self.powers(at + i * n, n);
                for (g, p) in powers.iter().enumerate() {
                    let t = (want >> (2 * g) & 3) as usize;
                    let share = p[t] * flat[g][t] / (p.iter().sum::<f32>() + 1e-12);
                    score += share;
                    hits += u32::from(share > 0.4);
                }
            }
            if score > best.0 {
                best = (score, hits, at);
            }
        }
        let (_, hits, at) = best;
        if hits < 22 {
            return None;
        }
        let mut heard = [[0.0f32; 4]; 4];
        for (i, sym) in SYNC.iter().enumerate() {
            let powers = self.powers(at + i * n, n);
            for g in 0..4 {
                let t = (sym >> (2 * g) & 3) as usize;
                heard[g][t] += powers[g][t];
            }
        }
        let weights = heard.map(|group| {
            let mean = group.iter().sum::<f32>() / 4.0;
            group.map(|p| (mean / p.max(1e-12)).clamp(0.25, 4.0))
        });
        Some((at, weights))
    }

    /// Reads `count` symbols, following the sender's clock. Returns where the next one starts.
    fn read_symbols(
        &self,
        from: usize,
        count: usize,
        n: usize,
        weights: &Weights,
    ) -> (Vec<u8>, Vec<f32>, usize) {
        let delta = (n / 12).max(3);
        let mut at = from;
        let (mut bytes, mut quality) = (Vec::new(), Vec::new());
        for _ in 0..count {
            let (sym, worst, here) = self.read_symbol(at, n, weights);
            let early = self.read_symbol(at.saturating_sub(delta), n, weights).2;
            let late = self.read_symbol(at + delta, n, weights).2;
            bytes.push(sym);
            quality.push(worst);
            if early > here * 1.02 && early > late {
                at -= delta / 3;
            } else if late > here * 1.02 && late > early {
                at += delta / 3;
            }
            at += n;
        }
        (bytes, quality, at)
    }
}

pub(super) fn decode_header(symbols: &[u8]) -> Option<usize> {
    let vote = |i: usize| {
        let (a, b, c) = (symbols[i], symbols[i + 2], symbols[i + 4]);
        hamming84_decode_nibble(a & b | a & c | b & c)
    };
    let ((lo, bad_lo), (hi, bad_hi)) = (vote(0), vote(1));
    let len = (lo | hi << 4) as usize;
    (!bad_lo && !bad_hi && (1..=MAX_PAYLOAD).contains(&len)).then_some(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_uses_every_tone_twice() {
        for g in 0..4 {
            for t in 0..4 {
                let uses = SYNC.iter().filter(|s| **s >> (2 * g) & 3 == t).count();
                assert_eq!(uses, 2, "group {g} tone {t}");
            }
        }
    }

    #[test]
    fn every_length_survives_encoding_with_errors() {
        for len in 1..=MAX_PAYLOAD {
            let payload: Vec<u8> = (0..len).map(|i| (i * 31 + len) as u8).collect();
            let mut body = encode_body(&payload);
            assert_eq!(body.len(), body_symbols(len));
            for i in (0..body.len()).step_by(17) {
                body[i] ^= 0x5A;
            }
            let quality = vec![1.0; body.len()];
            assert_eq!(decode_body(len, &body, &quality), Some(payload));
        }
    }
}
