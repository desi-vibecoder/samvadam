use crate::identity::{Identity, PeerId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u8 = 1;
pub const DEFAULT_TTL: u8 = 7;

#[derive(Debug, Error)]
pub enum PacketError {
    #[error("packet truncated")]
    Truncated,
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown message type: {0}")]
    UnknownMessageType(u8),
    #[error("lz4 decompression failed: {0}")]
    Decompress(String),
    #[error("invalid payload encoding: {0}")]
    InvalidPayload(String),
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MessageType {
    Announce = 1,
    PublicChat = 2,
    ChannelChat = 3,
    PrivateHandshake = 4,
    PrivateEncrypted = 5,
    Ack = 6,
    Fragment = 7,
    GossipSync = 8,
    Ping = 9,
}

impl TryFrom<u8> for MessageType {
    type Error = PacketError;

    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            1 => Ok(Self::Announce),
            2 => Ok(Self::PublicChat),
            3 => Ok(Self::ChannelChat),
            4 => Ok(Self::PrivateHandshake),
            5 => Ok(Self::PrivateEncrypted),
            6 => Ok(Self::Ack),
            7 => Ok(Self::Fragment),
            8 => Ok(Self::GossipSync),
            9 => Ok(Self::Ping),
            other => Err(PacketError::UnknownMessageType(other)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PacketFlags(pub u8);

impl PacketFlags {
    pub const HAS_RECIPIENT: u8 = 1 << 0;
    pub const COMPRESSED_LZ4: u8 = 1 << 1;
    pub const SIGNED: u8 = 1 << 2;
    pub const ENCRYPTED: u8 = 1 << 3;

    pub fn contains(self, bit: u8) -> bool {
        (self.0 & bit) != 0
    }

    pub fn set(&mut self, bit: u8, val: bool) {
        if val {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub version: u8,
    pub msg_type: MessageType,
    pub ttl: u8,
    pub flags: PacketFlags,
    pub timestamp: u32,
    pub sender: PeerId,
    pub recipient: Option<PeerId>,
    pub payload: Vec<u8>,
    pub signature: Option<[u8; 64]>,
}

impl Packet {
    pub fn new(
        msg_type: MessageType,
        sender: PeerId,
        recipient: Option<PeerId>,
        timestamp: u32,
        raw_payload: Vec<u8>,
    ) -> Self {
        let mut flags = PacketFlags::default();
        flags.set(PacketFlags::HAS_RECIPIENT, recipient.is_some());

        // Automatically compress with LZ4 when it strictly saves bytes
        let payload = if raw_payload.len() >= 24 {
            let compressed = lz4_flex::compress_prepend_size(&raw_payload);
            if compressed.len() < raw_payload.len() {
                flags.set(PacketFlags::COMPRESSED_LZ4, true);
                compressed
            } else {
                raw_payload
            }
        } else {
            raw_payload
        };

        Self {
            version: PROTOCOL_VERSION,
            msg_type,
            ttl: DEFAULT_TTL,
            flags,
            timestamp,
            sender,
            recipient,
            payload,
            signature: None,
        }
    }

    pub fn decompressed_payload(&self) -> Result<Vec<u8>, PacketError> {
        if self.flags.contains(PacketFlags::COMPRESSED_LZ4) {
            lz4_flex::decompress_size_prepended(&self.payload)
                .map_err(|e| PacketError::Decompress(e.to_string()))
        } else {
            Ok(self.payload.clone())
        }
    }

    /// Canonical bytes covered by the Ed25519 signature (excludes `ttl` so relays can decrement TTL).
    pub fn signing_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(20 + self.payload.len());
        out.push(self.version);
        out.push(self.msg_type as u8);
        // Strip SIGNED bit from signed transcript consistency? No, sign with SIGNED bit set.
        let mut flags_byte = self.flags.0;
        flags_byte |= PacketFlags::SIGNED;
        out.push(flags_byte);
        out.extend_from_slice(&self.timestamp.to_be_bytes());
        out.extend_from_slice(&self.sender.0);
        if let Some(r) = self.recipient {
            out.extend_from_slice(&r.0);
        }
        let len = self.payload.len() as u16;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn sign(&mut self, identity: &Identity) {
        self.flags.set(PacketFlags::SIGNED, true);
        let transcript = self.signing_bytes();
        self.signature = Some(identity.sign(&transcript));
    }

    pub fn verify_signature(&self, ed25519_pub: &[u8; 32]) -> bool {
        let Some(sig) = &self.signature else {
            return false;
        };
        if !self.flags.contains(PacketFlags::SIGNED) {
            return false;
        }
        let transcript = self.signing_bytes();
        Identity::verify(ed25519_pub, &transcript, sig)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut flags = self.flags;
        flags.set(PacketFlags::HAS_RECIPIENT, self.recipient.is_some());
        flags.set(PacketFlags::SIGNED, self.signature.is_some());

        let extra = if self.recipient.is_some() { 8 } else { 0 }
            + if self.signature.is_some() { 64 } else { 0 };
        let mut buf = Vec::with_capacity(18 + extra + self.payload.len());
        buf.push(self.version);
        buf.push(self.msg_type as u8);
        buf.push(self.ttl);
        buf.push(flags.0);
        buf.extend_from_slice(&self.timestamp.to_be_bytes());
        buf.extend_from_slice(&self.sender.0);
        if let Some(r) = self.recipient {
            buf.extend_from_slice(&r.0);
        }
        let plen = u16::try_from(self.payload.len()).unwrap_or(u16::MAX);
        buf.extend_from_slice(&plen.to_be_bytes());
        buf.extend_from_slice(&self.payload[..plen as usize]);
        if let Some(sig) = self.signature {
            buf.extend_from_slice(&sig);
        }
        buf
    }

    pub fn decode(data: &[u8]) -> Result<Self, PacketError> {
        if data.len() < 18 {
            return Err(PacketError::Truncated);
        }
        let version = data[0];
        if version != PROTOCOL_VERSION {
            return Err(PacketError::UnsupportedVersion(version));
        }
        let msg_type = MessageType::try_from(data[1])?;
        let ttl = data[2];
        let flags = PacketFlags(data[3]);
        let timestamp = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        let mut sender = [0u8; 8];
        sender.copy_from_slice(&data[8..16]);
        let mut cursor = 16;

        let recipient = if flags.contains(PacketFlags::HAS_RECIPIENT) {
            if data.len() < cursor + 8 {
                return Err(PacketError::Truncated);
            }
            let mut r = [0u8; 8];
            r.copy_from_slice(&data[cursor..cursor + 8]);
            cursor += 8;
            Some(PeerId(r))
        } else {
            None
        };

        if data.len() < cursor + 2 {
            return Err(PacketError::Truncated);
        }
        let plen = u16::from_be_bytes([data[cursor], data[cursor + 1]]) as usize;
        cursor += 2;

        if data.len() < cursor + plen {
            return Err(PacketError::Truncated);
        }
        let payload = data[cursor..cursor + plen].to_vec();
        cursor += plen;

        let signature = if flags.contains(PacketFlags::SIGNED) {
            if data.len() < cursor + 64 {
                return Err(PacketError::Truncated);
            }
            let mut sig = [0u8; 64];
            sig.copy_from_slice(&data[cursor..cursor + 64]);
            Some(sig)
        } else {
            None
        };

        Ok(Self {
            version,
            msg_type,
            ttl,
            flags,
            timestamp,
            sender: PeerId(sender),
            recipient,
            payload,
            signature,
        })
    }
}

/// Compact announce payload carrying keys, nickname, and supported transport bitmask.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AnnouncePayload {
    pub nick: String,
    pub x25519_public: [u8; 32],
    pub ed25519_public: [u8; 32],
    /// Bitmask: 1=Sound, 2=Wifi, 4=Bluetooth
    pub transports_mask: u8,
    pub neighbors: Vec<PeerId>,
}

impl AnnouncePayload {
    pub fn to_bytes(&self) -> Vec<u8> {
        let nick_bytes = self.nick.as_bytes();
        let nick_len = nick_bytes.len().min(32) as u8;
        let neigh_len = self.neighbors.len().min(8) as u8;
        let mut out = Vec::with_capacity(1 + nick_len as usize + 65 + 1 + neigh_len as usize * 8);
        out.push(nick_len);
        out.extend_from_slice(&nick_bytes[..nick_len as usize]);
        out.extend_from_slice(&self.x25519_public);
        out.extend_from_slice(&self.ed25519_public);
        out.push(self.transports_mask);
        out.push(neigh_len);
        for n in self.neighbors.iter().take(8) {
            out.extend_from_slice(&n.0);
        }
        out
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self, PacketError> {
        if data.is_empty() {
            return Err(PacketError::Truncated);
        }
        let nick_len = data[0] as usize;
        if data.len() < 1 + nick_len + 66 {
            return Err(PacketError::Truncated);
        }
        let nick = String::from_utf8_lossy(&data[1..1 + nick_len]).to_string();
        let mut idx = 1 + nick_len;
        let mut x25519_public = [0u8; 32];
        x25519_public.copy_from_slice(&data[idx..idx + 32]);
        idx += 32;
        let mut ed25519_public = [0u8; 32];
        ed25519_public.copy_from_slice(&data[idx..idx + 32]);
        idx += 32;
        let transports_mask = data[idx];
        idx += 1;
        let neigh_len = data[idx] as usize;
        idx += 1;
        if data.len() < idx + neigh_len * 8 {
            return Err(PacketError::Truncated);
        }
        let mut neighbors = Vec::with_capacity(neigh_len);
        for _ in 0..neigh_len {
            let mut p = [0u8; 8];
            p.copy_from_slice(&data[idx..idx + 8]);
            idx += 8;
            neighbors.push(PeerId(p));
        }
        Ok(Self {
            nick,
            x25519_public,
            ed25519_public,
            transports_mask,
            neighbors,
        })
    }
}

/// Compact chat message payload (used inside PublicChat / ChannelChat / encrypted PMs).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatPayload {
    pub msg_id: [u8; 8],
    pub channel: String,
    pub nick: String,
    pub text: String,
}

impl ChatPayload {
    pub fn to_bytes(&self) -> Vec<u8> {
        let ch = self.channel.as_bytes();
        let ch_len = ch.len().min(32) as u8;
        let nk = self.nick.as_bytes();
        let nk_len = nk.len().min(32) as u8;
        let tx = self.text.as_bytes();
        let mut out = Vec::with_capacity(10 + ch_len as usize + nk_len as usize + tx.len());
        out.extend_from_slice(&self.msg_id);
        out.push(ch_len);
        out.extend_from_slice(&ch[..ch_len as usize]);
        out.push(nk_len);
        out.extend_from_slice(&nk[..nk_len as usize]);
        out.extend_from_slice(tx);
        out
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self, PacketError> {
        if data.len() < 10 {
            return Err(PacketError::Truncated);
        }
        let mut msg_id = [0u8; 8];
        msg_id.copy_from_slice(&data[0..8]);
        let ch_len = data[8] as usize;
        if data.len() < 10 + ch_len {
            return Err(PacketError::Truncated);
        }
        let channel = String::from_utf8_lossy(&data[9..9 + ch_len]).to_string();
        let nk_len = data[9 + ch_len] as usize;
        let text_start = 10 + ch_len + nk_len;
        if data.len() < text_start {
            return Err(PacketError::Truncated);
        }
        let nick = String::from_utf8_lossy(&data[10 + ch_len..text_start]).to_string();
        let text = String::from_utf8_lossy(&data[text_start..]).to_string();
        Ok(Self {
            msg_id,
            channel,
            nick,
            text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_roundtrip_and_ttl_invariant_signature() {
        let id = Identity::generate("bob");
        let chat = ChatPayload {
            msg_id: [1, 2, 3, 4, 5, 6, 7, 8],
            channel: "#mesh".into(),
            nick: "bob".into(),
            text: "hello over sound, wifi, and bluetooth mesh! repeating text for lz4 compression test".into(),
        };
        let mut pkt = Packet::new(
            MessageType::ChannelChat,
            id.peer_id,
            None,
            1700000000,
            chat.to_bytes(),
        );
        pkt.sign(&id);

        let encoded = pkt.encode();
        let mut decoded = Packet::decode(&encoded).unwrap();
        assert!(decoded.verify_signature(&id.ed25519_public));

        // Relay decrements TTL; signature MUST remain valid
        decoded.ttl -= 1;
        assert!(decoded.verify_signature(&id.ed25519_public));

        let recovered = ChatPayload::from_bytes(&decoded.decompressed_payload().unwrap()).unwrap();
        assert_eq!(recovered, chat);
    }
}
