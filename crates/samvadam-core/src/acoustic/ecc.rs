/// CRC-16/CCITT-FALSE
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Encodes a 4-bit nibble (0..16) into an 8-bit Hamming(8,4) SECDED codeword.
/// Bit layout (LSB..MSB): [d0, d1, d2, d3, p0, p1, p2, p3]
pub fn hamming84_encode_nibble(nibble: u8) -> u8 {
    let d0 = nibble & 1;
    let d1 = (nibble >> 1) & 1;
    let d2 = (nibble >> 2) & 1;
    let d3 = (nibble >> 3) & 1;
    let p0 = d0 ^ d1 ^ d3;
    let p1 = d0 ^ d2 ^ d3;
    let p2 = d1 ^ d2 ^ d3;
    let p3 = d0 ^ d1 ^ d2 ^ d3 ^ p0 ^ p1 ^ p2;
    d0 | (d1 << 1) | (d2 << 2) | (d3 << 3) | (p0 << 4) | (p1 << 5) | (p2 << 6) | (p3 << 7)
}

/// Decodes an 8-bit Hamming(8,4) codeword, correcting any single-bit error.
/// Returns `(nibble, double_error_detected)`.
pub fn hamming84_decode_nibble(mut cw: u8) -> (u8, bool) {
    let d0 = cw & 1;
    let d1 = (cw >> 1) & 1;
    let d2 = (cw >> 2) & 1;
    let d3 = (cw >> 3) & 1;
    let p0 = (cw >> 4) & 1;
    let p1 = (cw >> 5) & 1;
    let p2 = (cw >> 6) & 1;

    let s0 = p0 ^ d0 ^ d1 ^ d3;
    let s1 = p1 ^ d0 ^ d2 ^ d3;
    let s2 = p2 ^ d1 ^ d2 ^ d3;
    let syndrome = s0 | (s1 << 1) | (s2 << 2);
    let overall_parity = (cw.count_ones() & 1) as u8;

    if syndrome != 0 {
        if overall_parity == 0 {
            return (cw & 0x0F, true);
        }
        let flip_bit = match syndrome {
            0b011 => Some(0),
            0b101 => Some(1),
            0b110 => Some(2),
            0b111 => Some(3),
            0b001 => Some(4),
            0b010 => Some(5),
            0b100 => Some(6),
            _ => None,
        };
        if let Some(bit) = flip_bit {
            cw ^= 1 << bit;
        }
    }
    (cw & 0x0F, false)
}

pub fn encode_bytes_fec(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() * 2);
    for &b in raw {
        out.push(hamming84_encode_nibble(b & 0x0F));
        out.push(hamming84_encode_nibble((b >> 4) & 0x0F));
    }
    out
}

pub fn decode_bytes_fec(encoded: &[u8]) -> Option<Vec<u8>> {
    if encoded.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.chunks_exact(2) {
        let (lo, err0) = hamming84_decode_nibble(pair[0]);
        let (hi, err1) = hamming84_decode_nibble(pair[1]);
        if err0 || err1 {
            return None;
        }
        out.push(lo | (hi << 4));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hamming84_corrects_every_single_bit_flip() {
        for nibble in 0..16u8 {
            let cw = hamming84_encode_nibble(nibble);
            for bit in 0..8 {
                let corrupted = cw ^ (1 << bit);
                let (decoded, unrecoverable) = hamming84_decode_nibble(corrupted);
                assert!(!unrecoverable);
                assert_eq!(decoded, nibble);
            }
            let dbl = cw ^ 0b0000_0011;
            let (_, unrecoverable) = hamming84_decode_nibble(dbl);
            assert!(unrecoverable);
        }
    }
}
