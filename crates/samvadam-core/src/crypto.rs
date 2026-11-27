use crate::identity::PeerId;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use snow::{Builder, HandshakeState, TransportState};
use std::collections::HashMap;
use thiserror::Error;
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_SHA256";

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("noise error: {0}")]
    Noise(String),
    #[error("aead encryption failed")]
    Aead,
    #[error("no active session for peer {0}")]
    NoSession(PeerId),
}

enum PeerSession {
    Handshaking(HandshakeState),
    Transport(TransportState),
}

/// Manages Noise XX live sessions for forward-secret E2EE private messaging.
pub struct NoiseManager {
    local_static_x25519: [u8; 32],
    sessions: HashMap<PeerId, PeerSession>,
}

impl NoiseManager {
    pub fn new(local_static_x25519: [u8; 32]) -> Self {
        Self {
            local_static_x25519,
            sessions: HashMap::new(),
        }
    }

    pub fn has_transport(&self, peer: &PeerId) -> bool {
        matches!(self.sessions.get(peer), Some(PeerSession::Transport(_)))
    }

    pub fn clear(&mut self, new_static_x25519: [u8; 32]) {
        self.local_static_x25519 = new_static_x25519;
        self.sessions.clear();
    }

    pub fn initiate_handshake(&mut self, peer: PeerId) -> Result<Vec<u8>, CryptoError> {
        let params = NOISE_PARAMS
            .parse()
            .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;
        let mut hs = Builder::new(params)
            .local_private_key(&self.local_static_x25519)
            .build_initiator()
            .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;

        let mut buf = vec![0u8; 256];
        let len = hs
            .write_message(&[], &mut buf)
            .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;
        buf.truncate(len);
        self.sessions.insert(peer, PeerSession::Handshaking(hs));
        Ok(buf)
    }

    /// Processes an incoming Noise XX handshake message.
    /// Returns `(optional_reply, became_ready)`.
    pub fn handle_handshake(
        &mut self,
        peer: PeerId,
        incoming: &[u8],
    ) -> Result<(Option<Vec<u8>>, bool), CryptoError> {
        let mut hs = match self.sessions.remove(&peer) {
            Some(PeerSession::Handshaking(state)) => state,
            _ => {
                let params = NOISE_PARAMS
                    .parse()
                    .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;
                Builder::new(params)
                    .local_private_key(&self.local_static_x25519)
                    .build_responder()
                    .map_err(|e| CryptoError::Noise(format!("{e:?}")))?
            }
        };

        let mut read_buf = vec![0u8; 256];
        let _ = hs
            .read_message(incoming, &mut read_buf)
            .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;

        if hs.is_handshake_finished() {
            let transport = hs
                .into_transport_mode()
                .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;
            self.sessions
                .insert(peer, PeerSession::Transport(transport));
            return Ok((None, true));
        }

        let mut write_buf = vec![0u8; 256];
        let len = hs
            .write_message(&[], &mut write_buf)
            .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;
        write_buf.truncate(len);

        if hs.is_handshake_finished() {
            let transport = hs
                .into_transport_mode()
                .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;
            self.sessions
                .insert(peer, PeerSession::Transport(transport));
            Ok((Some(write_buf), true))
        } else {
            self.sessions.insert(peer, PeerSession::Handshaking(hs));
            Ok((Some(write_buf), false))
        }
    }

    pub fn encrypt(&mut self, peer: &PeerId, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let Some(PeerSession::Transport(ts)) = self.sessions.get_mut(peer) else {
            return Err(CryptoError::NoSession(*peer));
        };
        let mut buf = vec![0u8; plaintext.len() + 64];
        let len = ts
            .write_message(plaintext, &mut buf)
            .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;
        buf.truncate(len);
        Ok(buf)
    }

    pub fn decrypt(&mut self, peer: &PeerId, ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let Some(PeerSession::Transport(ts)) = self.sessions.get_mut(peer) else {
            return Err(CryptoError::NoSession(*peer));
        };
        let mut buf = vec![0u8; ciphertext.len() + 64];
        let len = ts
            .read_message(ciphertext, &mut buf)
            .map_err(|e| CryptoError::Noise(format!("{e:?}")))?;
        buf.truncate(len);
        Ok(buf)
    }
}

/// One-shot sealed envelope (ephemeral X25519 + ChaCha20-Poly1305) for store-and-forward
/// or single-packet acoustic private messages when multi-RTT Noise XX is unavailable.
/// Format: `eph_pub(32) || nonce(12) || ciphertext(sender_pub(32) || plaintext + tag(16))`
pub fn seal_one_shot(
    sender_x25519_pub: &[u8; 32],
    recipient_x25519_pub: &[u8; 32],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut eph_bytes = [0u8; 32];
    OsRng.fill_bytes(&mut eph_bytes);
    let eph_secret = X25519Secret::from(eph_bytes);
    let eph_pub = X25519Public::from(&eph_secret);
    let recip_pub = X25519Public::from(*recipient_x25519_pub);

    let shared = eph_secret.diffie_hellman(&recip_pub);
    let key_digest = Sha256::digest(shared.as_bytes());
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_digest));

    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);

    let mut inner = Vec::with_capacity(32 + plaintext.len());
    inner.extend_from_slice(sender_x25519_pub);
    inner.extend_from_slice(plaintext);

    let ct = cipher
        .encrypt(nonce, inner.as_slice())
        .map_err(|_| CryptoError::Aead)?;

    let mut out = Vec::with_capacity(44 + ct.len());
    out.extend_from_slice(eph_pub.as_bytes());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn open_one_shot(
    recipient_x25519_secret: &[u8; 32],
    sealed: &[u8],
) -> Result<([u8; 32], Vec<u8>), CryptoError> {
    if sealed.len() < 44 + 32 + 16 {
        return Err(CryptoError::Aead);
    }
    let mut eph_pub_bytes = [0u8; 32];
    eph_pub_bytes.copy_from_slice(&sealed[0..32]);
    let eph_pub = X25519Public::from(eph_pub_bytes);
    let secret = X25519Secret::from(*recipient_x25519_secret);
    let shared = secret.diffie_hellman(&eph_pub);
    let key_digest = Sha256::digest(shared.as_bytes());
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_digest));
    let nonce = Nonce::from_slice(&sealed[32..44]);

    let inner = cipher
        .decrypt(nonce, &sealed[44..])
        .map_err(|_| CryptoError::Aead)?;
    if inner.len() < 32 {
        return Err(CryptoError::Aead);
    }
    let mut sender_pub = [0u8; 32];
    sender_pub.copy_from_slice(&inner[..32]);
    Ok((sender_pub, inner[32..].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    #[test]
    fn noise_xx_handshake_and_transport() {
        let alice = Identity::generate("alice");
        let bob = Identity::generate("bob");

        let mut nm_a = NoiseManager::new(*alice.x25519_secret_bytes());
        let mut nm_b = NoiseManager::new(*bob.x25519_secret_bytes());

        let m1 = nm_a.initiate_handshake(bob.peer_id).unwrap();
        let (m2, ready_b1) = nm_b.handle_handshake(alice.peer_id, &m1).unwrap();
        assert!(!ready_b1);
        let (m3, ready_a) = nm_a.handle_handshake(bob.peer_id, &m2.unwrap()).unwrap();
        assert!(ready_a);
        let (m4, ready_b2) = nm_b.handle_handshake(alice.peer_id, &m3.unwrap()).unwrap();
        assert!(m4.is_none());
        assert!(ready_b2);

        let ct = nm_a.encrypt(&bob.peer_id, b"secret whisper").unwrap();
        let pt = nm_b.decrypt(&alice.peer_id, &ct).unwrap();
        assert_eq!(pt, b"secret whisper");
    }

    #[test]
    fn one_shot_seal_and_open() {
        let alice = Identity::generate("alice");
        let bob = Identity::generate("bob");
        let sealed = seal_one_shot(&alice.x25519_public, &bob.x25519_public, b"ping!").unwrap();
        let (sender_pub, pt) = open_one_shot(bob.x25519_secret_bytes(), &sealed).unwrap();
        assert_eq!(sender_pub, alice.x25519_public);
        assert_eq!(pt, b"ping!");
    }
}
