use std::collections::VecDeque;

/// Quiet time after hearing someone, so a reply starts only once the other phone listens again
/// (it ignores its own echo for about 0.22 s after sending).
const GAP_AFTER_RX_MS: f64 = 600.0;
const GAP_BETWEEN_TX_MS: f64 = 400.0;
/// Noise can look like the start of a message. Never wait longer than this for it to end.
const MAX_BUSY_WAIT_MS: f64 = 30_000.0;

/// Sound is one shared channel: frames go out one at a time, and only while nobody else is heard.
#[derive(Default)]
pub struct SoundTxQueue {
    frames: VecDeque<Vec<u8>>,
    not_before: f64,
    playing_until: f64,
    busy_since: Option<f64>,
}

impl SoundTxQueue {
    pub fn push(&mut self, frame: Vec<u8>) {
        self.frames.push_back(frame);
    }

    /// Removes any queued frame matching `is_same_kind` and appends `frame`, keeping only the
    /// newest copy instead of stacking redundant airtime. Returns the number of replaced frames.
    pub fn replace_matching<F>(&mut self, frame: Vec<u8>, mut is_same_kind: F) -> usize
    where
        F: FnMut(&[u8]) -> bool,
    {
        let before = self.frames.len();
        self.frames.retain(|f| !is_same_kind(f));
        let replaced = before - self.frames.len();
        self.frames.push_back(frame);
        replaced
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }

    /// Call regularly. Returns the next frame when it may be played now. `jitter_ms` is a random
    /// wait that keeps two phones from starting at the same moment.
    pub fn poll(&mut self, now_ms: f64, channel_busy: bool, jitter_ms: f64) -> Option<Vec<u8>> {
        if channel_busy {
            let since = *self.busy_since.get_or_insert(now_ms);
            if now_ms - since < MAX_BUSY_WAIT_MS {
                self.not_before = now_ms + GAP_AFTER_RX_MS + jitter_ms;
                return None;
            }
        } else {
            self.busy_since = None;
        }
        if now_ms < self.not_before {
            return None;
        }
        self.frames.pop_front()
    }

    /// Report that a frame is playing until `end_ms`. The random `jitter_ms` matters when two
    /// phones sent at the same moment: without it they would stay in step and never hear each other.
    pub fn sent_until(&mut self, end_ms: f64, jitter_ms: f64) {
        self.busy_since = None;
        self.playing_until = end_ms;
        self.not_before = end_ms + GAP_BETWEEN_TX_MS + jitter_ms;
    }

    pub fn is_playing(&self, now_ms: f64) -> bool {
        now_ms < self.playing_until
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_never_overlap() {
        let mut q = SoundTxQueue::default();
        q.push(vec![1]);
        q.push(vec![2]);
        assert_eq!(q.poll(0.0, false, 0.0), Some(vec![1]));
        q.sent_until(7000.0, 0.0);
        assert!(q.is_playing(6900.0) && !q.is_playing(7100.0));
        assert_eq!(q.poll(6900.0, false, 0.0), None);
        assert_eq!(q.poll(7400.0, false, 0.0), Some(vec![2]));
    }

    #[test]
    fn two_phones_that_started_together_drift_apart() {
        let (mut a, mut b) = (SoundTxQueue::default(), SoundTxQueue::default());
        a.push(vec![1]);
        b.push(vec![2]);
        a.sent_until(7000.0, 100.0);
        b.sent_until(7000.0, 1500.0);
        assert!(a.poll(7600.0, false, 0.0).is_some());
        // Bob now hears Alice and keeps waiting.
        assert!(b.poll(7700.0, true, 0.0).is_none());
        assert!(b.poll(14_000.0, true, 0.0).is_none());
        assert!(b.poll(14_700.0, false, 0.0).is_some());
    }

    #[test]
    fn waits_for_the_other_phone_then_leaves_a_gap() {
        let mut q = SoundTxQueue::default();
        q.push(vec![1]);
        assert_eq!(q.poll(1000.0, true, 200.0), None);
        assert_eq!(q.poll(1700.0, false, 0.0), None);
        assert_eq!(q.poll(1800.0, false, 0.0), Some(vec![1]));
    }

    #[test]
    fn noise_cannot_block_sending_forever() {
        let mut q = SoundTxQueue::default();
        q.push(vec![1]);
        let mut sent_at = None;
        for t in 0..400 {
            let now = t as f64 * 100.0;
            if q.poll(now, true, 0.0).is_some() {
                sent_at = Some(now);
                break;
            }
        }
        let at = sent_at.expect("must send eventually");
        assert!((30_000.0..32_000.0).contains(&at), "{at}");
    }

    #[test]
    fn replace_matching_drops_stale_frames_and_keeps_others() {
        let mut q = SoundTxQueue::default();
        q.push(vec![1, 10]); // announce 1
        q.push(vec![2, 20]); // chat
        q.push(vec![1, 11]); // announce 2
        let replaced = q.replace_matching(vec![1, 12], |f| f[0] == 1);
        assert_eq!(replaced, 2);
        assert_eq!(q.len(), 2);
        assert_eq!(q.poll(0.0, false, 0.0), Some(vec![2, 20]));
        assert_eq!(q.poll(0.0, false, 0.0), Some(vec![1, 12]));
        assert_eq!(q.poll(0.0, false, 0.0), None);
    }
}
