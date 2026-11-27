use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::str::FromStr;
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};
use zeroize::Zeroize;

/// Short 8-byte peer identifier derived from the first 8 bytes of SHA-256(x25519_public).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PeerId(pub [u8; 8]);

impl PeerId {
    pub const BROADCAST: PeerId = PeerId([0xff; 8]);

    pub fn from_x25519_public(pub_bytes: &[u8; 32]) -> Self {
        let hash = Sha256::digest(pub_bytes);
        let mut id = [0u8; 8];
        id.copy_from_slice(&hash[..8]);
        PeerId(id)
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn short_hex(&self) -> String {
        hex::encode(&self.0[..4])
    }

    pub fn is_broadcast(&self) -> bool {
        *self == Self::BROADCAST
    }
}

impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeerId({})", self.to_hex())
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_hex())
    }
}

impl FromStr for PeerId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let cleaned = s.trim().trim_start_matches('@');
        let bytes = hex::decode(cleaned).map_err(|e| format!("invalid peer hex: {e}"))?;
        if bytes.len() != 8 {
            return Err(format!("expected 8 bytes (16 hex chars), got {}", bytes.len()));
        }
        let mut arr = [0u8; 8];
        arr.copy_from_slice(&bytes);
        Ok(PeerId(arr))
    }
}

/// Persistent cryptographic identity for a Samvadam node.
#[derive(Clone)]
pub struct Identity {
    pub nick: String,
    x25519_secret: [u8; 32],
    pub x25519_public: [u8; 32],
    ed25519_secret: [u8; 32],
    pub ed25519_public: [u8; 32],
    pub peer_id: PeerId,
}

#[derive(Serialize, Deserialize)]
pub struct IdentitySnapshot {
    pub nick: String,
    pub x25519_secret: [u8; 32],
    pub ed25519_secret: [u8; 32],
}

impl Drop for Identity {
    fn drop(&mut self) {
        self.x25519_secret.zeroize();
        self.ed25519_secret.zeroize();
    }
}

impl Identity {
    pub fn generate(nick: impl Into<String>) -> Self {
        let mut x_bytes = [0u8; 32];
        let mut ed_bytes = [0u8; 32];
        OsRng.fill_bytes(&mut x_bytes);
        OsRng.fill_bytes(&mut ed_bytes);
        Self::from_secrets(nick, x_bytes, ed_bytes)
    }

    pub fn from_secrets(
        nick: impl Into<String>,
        x25519_secret: [u8; 32],
        ed25519_secret: [u8; 32],
    ) -> Self {
        let x_static = X25519Secret::from(x25519_secret);
        let x_pub = X25519Public::from(&x_static);
        let ed_signing = SigningKey::from_bytes(&ed25519_secret);
        let ed_pub = ed_signing.verifying_key();

        let x25519_public = x_pub.to_bytes();
        let ed25519_public = ed_pub.to_bytes();
        let peer_id = PeerId::from_x25519_public(&x25519_public);

        Self {
            nick: nick.into(),
            x25519_secret,
            x25519_public,
            ed25519_secret,
            ed25519_public,
            peer_id,
        }
    }

    pub fn from_snapshot(snap: IdentitySnapshot) -> Self {
        Self::from_secrets(snap.nick, snap.x25519_secret, snap.ed25519_secret)
    }

    pub fn to_snapshot(&self) -> IdentitySnapshot {
        IdentitySnapshot {
            nick: self.nick.clone(),
            x25519_secret: self.x25519_secret,
            ed25519_secret: self.ed25519_secret,
        }
    }

    pub fn x25519_secret_bytes(&self) -> &[u8; 32] {
        &self.x25519_secret
    }

    pub fn fingerprint_hex(&self) -> String {
        let hash = Sha256::digest(self.x25519_public);
        hex::encode(&hash[..16])
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        let signing = SigningKey::from_bytes(&self.ed25519_secret);
        let sig: Signature = signing.sign(message);
        sig.to_bytes()
    }

    pub fn verify(ed25519_public: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
        let Ok(vk) = VerifyingKey::from_bytes(ed25519_public) else {
            return false;
        };
        let sig = Signature::from_bytes(signature);
        vk.verify(message, &sig).is_ok()
    }

    /// Emergency panic wipe: zeroes secrets in place and generates a brand-new ephemeral identity.
    pub fn wipe(&mut self) {
        self.x25519_secret.zeroize();
        self.ed25519_secret.zeroize();
        let fresh_nick = format!("anon-{}", (OsRng.next_u32() % 9000) + 1000);
        *self = Self::generate(fresh_nick);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_verify_and_wipe() {
        let mut id = Identity::generate("alice");
        let old_peer = id.peer_id;
        let msg = b"hello mesh";
        let sig = id.sign(msg);
        assert!(Identity::verify(&id.ed25519_public, msg, &sig));
        assert!(!Identity::verify(&id.ed25519_public, b"tampered", &sig));

        id.wipe();
        assert_ne!(id.peer_id, old_peer);
    }
}
