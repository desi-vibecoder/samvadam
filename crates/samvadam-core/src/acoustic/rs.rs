//! Reed-Solomon coding over GF(256). With `parity` extra bytes a block survives `parity / 2`
//! wrong bytes, or `parity` bytes known to be missing, or a mix of both.

struct Gf {
    exp: [u8; 512],
    log: [u8; 256],
}

const fn tables() -> Gf {
    let (mut exp, mut log) = ([0u8; 512], [0u8; 256]);
    let (mut x, mut i) = (1u16, 0usize);
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11D;
        }
        i += 1;
    }
    Gf { exp, log }
}

static GF: Gf = tables();

fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    GF.exp[GF.log[a as usize] as usize + GF.log[b as usize] as usize]
}

fn inv(a: u8) -> u8 {
    GF.exp[255 - GF.log[a as usize] as usize]
}

/// Value at `x` of a polynomial with its lowest coefficient first.
fn eval(poly: &[u8], x: u8) -> u8 {
    poly.iter().rev().fold(0, |acc, c| mul(acc, x) ^ c)
}

fn syndromes(block: &[u8], parity: usize) -> Vec<u8> {
    (0..parity)
        .map(|j| block.iter().fold(0, |acc, b| mul(acc, GF.exp[j]) ^ b))
        .collect()
}

/// Returns `data` followed by `parity` check bytes. At most 255 bytes in total.
pub fn encode(data: &[u8], parity: usize) -> Vec<u8> {
    debug_assert!(data.len() + parity <= 255);
    // Generator polynomial, highest coefficient first.
    let mut gen = vec![1u8];
    for j in 0..parity {
        gen.push(0);
        for k in (1..gen.len()).rev() {
            gen[k] ^= mul(gen[k - 1], GF.exp[j]);
        }
    }
    let mut out = data.to_vec();
    out.resize(data.len() + parity, 0);
    for i in 0..data.len() {
        let lead = out[i];
        for (k, g) in gen.iter().enumerate().skip(1) {
            out[i + k] ^= mul(*g, lead);
        }
    }
    out[..data.len()].copy_from_slice(data);
    out
}

/// Repairs `block` in place. `missing` lists positions already known to be unreliable.
/// Returns false, possibly after changing `block`, when there is too much damage.
pub fn correct(block: &mut [u8], parity: usize, missing: &[usize]) -> bool {
    let synd = syndromes(block, parity);
    if synd.iter().all(|s| *s == 0) {
        return true;
    }
    if missing.len() > parity {
        return false;
    }
    let n = block.len();
    let locator_of = |pos: usize| GF.exp[n - 1 - pos];

    // Berlekamp-Massey, started from the locations we already know.
    let mut lambda = vec![0u8; parity + 1];
    lambda[0] = 1;
    for pos in missing {
        for k in (1..=parity).rev() {
            lambda[k] ^= mul(lambda[k - 1], locator_of(*pos));
        }
    }
    let known = missing.len();
    let mut prev = lambda.clone();
    let mut errors = known;
    for r in known..parity {
        let delta = (0..=r).fold(0, |acc, k| acc ^ mul(lambda[k], synd[r - k]));
        prev.rotate_right(1);
        prev[0] = 0;
        if delta != 0 {
            let old = lambda.clone();
            for k in 0..=parity {
                lambda[k] ^= mul(delta, prev[k]);
            }
            if 2 * errors <= r + known {
                errors = r + 1 + known - errors;
                let scale = inv(delta);
                prev = old.iter().map(|c| mul(*c, scale)).collect();
            }
        }
    }

    let omega: Vec<u8> = (0..parity)
        .map(|i| (0..=i).fold(0, |acc, k| acc ^ mul(lambda[k], synd[i - k])))
        .collect();
    // The derivative keeps only the odd terms in GF(2^8).
    let slope: Vec<u8> = (0..parity)
        .map(|i| if i % 2 == 0 { lambda[i + 1] } else { 0 })
        .collect();
    for (pos, byte) in block.iter_mut().enumerate() {
        let x = locator_of(pos);
        let x_inv = inv(x);
        if eval(&lambda, x_inv) == 0 {
            let d = eval(&slope, x_inv);
            if d == 0 {
                return false;
            }
            *byte ^= mul(x, mul(eval(&omega, x_inv), inv(d)));
        }
    }
    syndromes(block, parity).iter().all(|s| *s == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, seq::index::sample, Rng, SeedableRng};

    #[test]
    fn repairs_everything_within_its_limit() {
        let mut rng = StdRng::seed_from_u64(7);
        for round in 0..3000 {
            let parity = [20, 28][round % 2];
            let len = rng.gen_range(1..=120);
            let data: Vec<u8> = (0..len).map(|_| rng.gen()).collect();
            let clean = encode(&data, parity);
            assert_eq!(&clean[..len], &data[..]);

            let missing = rng.gen_range(0..=parity.min(clean.len()));
            let wrong = ((parity - missing) / 2).min(clean.len() - missing);
            let hit = sample(&mut rng, clean.len(), missing + wrong).into_vec();
            let mut block = clean.clone();
            for pos in &hit {
                block[*pos] = rng.gen();
            }
            assert!(correct(&mut block, parity, &hit[..missing]), "{round}");
            assert_eq!(block, clean, "{round}");
        }
    }

    #[test]
    fn random_noise_never_panics_or_hangs() {
        let mut rng = StdRng::seed_from_u64(8);
        for _ in 0..3000 {
            let len = rng.gen_range(21..=150);
            let mut block: Vec<u8> = (0..len).map(|_| rng.gen()).collect();
            let missing = sample(&mut rng, len, 15).into_vec();
            correct(&mut block, 20, &missing);
        }
    }
}
