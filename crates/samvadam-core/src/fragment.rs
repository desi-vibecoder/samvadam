use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct FragmentChunk {
    pub frag_id: [u8; 8],
    pub index: u16,
    pub total: u16,
    pub data: Vec<u8>,
}

impl FragmentChunk {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.data.len());
        out.extend_from_slice(&self.frag_id);
        out.extend_from_slice(&self.index.to_be_bytes());
        out.extend_from_slice(&self.total.to_be_bytes());
        out.extend_from_slice(&self.data);
        out
    }

    pub fn from_bytes(raw: &[u8]) -> Option<Self> {
        if raw.len() < 12 {
            return None;
        }
        let mut frag_id = [0u8; 8];
        frag_id.copy_from_slice(&raw[0..8]);
        let index = u16::from_be_bytes([raw[8], raw[9]]);
        let total = u16::from_be_bytes([raw[10], raw[11]]);
        if total == 0 || index >= total {
            return None;
        }
        Some(Self {
            frag_id,
            index,
            total,
            data: raw[12..].to_vec(),
        })
    }
}

pub fn split_into_fragments(
    data: &[u8],
    max_chunk_payload: usize,
    frag_id: [u8; 8],
) -> Vec<FragmentChunk> {
    let chunk_size = max_chunk_payload.max(16);
    let parts: Vec<&[u8]> = data.chunks(chunk_size).collect();
    let total = parts.len().max(1) as u16;
    if parts.is_empty() {
        return vec![FragmentChunk {
            frag_id,
            index: 0,
            total: 1,
            data: Vec::new(),
        }];
    }
    parts
        .into_iter()
        .enumerate()
        .map(|(i, slice)| FragmentChunk {
            frag_id,
            index: i as u16,
            total,
            data: slice.to_vec(),
        })
        .collect()
}

struct PendingAssembly {
    created_at: u32,
    total: u16,
    parts: Vec<Option<Vec<u8>>>,
    received: u16,
}

pub struct Reassembler {
    pending: HashMap<[u8; 8], PendingAssembly>,
    max_assemblies: usize,
    timeout_secs: u32,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new(64, 30)
    }
}

impl Reassembler {
    pub fn new(max_assemblies: usize, timeout_secs: u32) -> Self {
        Self {
            pending: HashMap::new(),
            max_assemblies,
            timeout_secs,
        }
    }

    pub fn prune(&mut self, now: u32) {
        self.pending
            .retain(|_, v| now.saturating_sub(v.created_at) <= self.timeout_secs);
    }

    pub fn ingest(&mut self, now: u32, chunk: FragmentChunk) -> Option<Vec<u8>> {
        self.prune(now);
        if !self.pending.contains_key(&chunk.frag_id) && self.pending.len() >= self.max_assemblies {
            if let Some(oldest_key) = self
                .pending
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| *k)
            {
                self.pending.remove(&oldest_key);
            }
        }

        let entry = self
            .pending
            .entry(chunk.frag_id)
            .or_insert_with(|| PendingAssembly {
                created_at: now,
                total: chunk.total,
                parts: vec![None; chunk.total as usize],
                received: 0,
            });

        if entry.total != chunk.total || (chunk.index as usize) >= entry.parts.len() {
            return None;
        }
        if entry.parts[chunk.index as usize].is_none() {
            entry.parts[chunk.index as usize] = Some(chunk.data);
            entry.received += 1;
        }

        if entry.received == entry.total {
            let finished = self.pending.remove(&chunk.frag_id)?;
            let mut full = Vec::new();
            for part in finished.parts.into_iter().flatten() {
                full.extend_from_slice(&part);
            }
            Some(full)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_reassemble_out_of_order() {
        let raw = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".to_vec();
        let chunks = split_into_fragments(&raw, 16, [9; 8]);
        assert_eq!(chunks.len(), 4);

        let mut re = Reassembler::default();
        assert!(re.ingest(100, chunks[2].clone()).is_none());
        assert!(re.ingest(101, chunks[0].clone()).is_none());
        assert!(re.ingest(102, chunks[3].clone()).is_none());
        let done = re.ingest(103, chunks[1].clone()).unwrap();
        assert_eq!(done, raw);
    }
}
