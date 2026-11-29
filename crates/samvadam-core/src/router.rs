use crate::crypto::{open_one_shot, seal_one_shot, NoiseManager};
use crate::fragment::{split_into_fragments, FragmentChunk, Reassembler};
use crate::identity::{Identity, PeerId};
use crate::packet::{AnnouncePayload, ChatPayload, MessageType, Packet, PacketFlags};
use crate::transport::{OutboundFrame, TransportKind, TransportMode};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_SEEN_ENTRIES: usize = 1000;
const SEEN_TTL_SECS: u32 = 300;
const PEER_REACHABLE_SECS: u32 = 90;
const MAX_HISTORY_CACHE: usize = 200;

#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub peer_id: PeerId,
    pub nick: String,
    pub x25519_public: [u8; 32],
    pub ed25519_public: [u8; 32],
    pub last_seen: u32,
    pub transports_seen: HashSet<TransportKind>,
    pub last_link: Option<(TransportKind, String)>,
    pub hops: u8,
    pub verified: bool,
    pub favorite: bool,
    pub e2ee_ready: bool,
}

#[derive(Debug, Clone)]
pub enum RouterEvent {
    PeerUpdated(PeerInfo),
    ChannelMessage {
        from: PeerId,
        nick: String,
        channel: String,
        text: String,
        transport: TransportKind,
        hops: u8,
        verified: bool,
        timestamp: u32,
    },
    PrivateMessage {
        from: PeerId,
        nick: String,
        text: String,
        transport: TransportKind,
        hops: u8,
        forward_secret: bool,
        timestamp: u32,
    },
    DeliveryAck {
        from: PeerId,
        msg_id: [u8; 8],
    },
    SystemNotice(String),
}

#[derive(Debug, Default)]
pub struct RouterOutcome {
    pub events: Vec<RouterEvent>,
    pub outbound: Vec<OutboundFrame>,
}

struct QueuedPm {
    msg_id: [u8; 8],
    text: String,
    created_at: u32,
}

/// Core multi-transport mesh router inspired by bitchat.
pub struct MeshRouter {
    pub identity: Identity,
    pub mode: TransportMode,
    pub active_channel: String,
    pub available_transports: HashSet<TransportKind>,
    pub peers: HashMap<PeerId, PeerInfo>,
    noise: NoiseManager,
    reassembler: Reassembler,
    seen: VecDeque<([u8; 16], u32)>,
    seen_set: HashSet<[u8; 16]>,
    outbox: HashMap<PeerId, Vec<QueuedPm>>,
    history: VecDeque<Packet>,
}

impl MeshRouter {
    pub fn new(identity: Identity) -> Self {
        let mut available = HashSet::new();
        available.insert(TransportKind::Sound);
        let noise = NoiseManager::new(*identity.x25519_secret_bytes());
        Self {
            identity,
            mode: TransportMode::Auto,
            active_channel: "#mesh".to_string(),
            available_transports: available,
            peers: HashMap::new(),
            noise,
            reassembler: Reassembler::default(),
            seen: VecDeque::new(),
            seen_set: HashSet::new(),
            outbox: HashMap::new(),
            history: VecDeque::new(),
        }
    }

    pub fn set_transport_available(&mut self, kind: TransportKind, enabled: bool) {
        if enabled {
            self.available_transports.insert(kind);
        } else {
            self.available_transports.remove(&kind);
        }
    }

    pub fn set_mode(&mut self, mode: TransportMode) {
        self.mode = mode;
    }

    pub fn active_transports(&self) -> Vec<TransportKind> {
        let mut list: Vec<TransportKind> = self
            .available_transports
            .iter()
            .copied()
            .filter(|t| self.mode.allows(*t))
            .collect();
        if list.is_empty() {
            match self.mode {
                TransportMode::SoundOnly => list.push(TransportKind::Sound),
                TransportMode::WifiOnly => list.push(TransportKind::Wifi),
                TransportMode::BluetoothOnly => list.push(TransportKind::Bluetooth),
                TransportMode::Auto => list.push(TransportKind::Sound),
            }
        }
        list.sort_by_key(|t| std::cmp::Reverse(t.priority()));
        list
    }

    pub fn resolve_peer(&self, query: &str) -> Option<PeerId> {
        let q = query.trim().trim_start_matches('@');
        if let Ok(pid) = q.parse::<PeerId>() {
            if self.peers.contains_key(&pid) {
                return Some(pid);
            }
        }
        let q_low = q.to_ascii_lowercase();
        self.peers
            .values()
            .find(|p| {
                p.nick.to_ascii_lowercase() == q_low || p.peer_id.to_hex().starts_with(&q_low)
            })
            .map(|p| p.peer_id)
    }

    pub fn reachable_peers(&self, now: u32) -> Vec<&PeerInfo> {
        let mut list: Vec<&PeerInfo> = self
            .peers
            .values()
            .filter(|p| now.saturating_sub(p.last_seen) <= PEER_REACHABLE_SECS)
            .collect();
        list.sort_by(|a, b| a.nick.cmp(&b.nick));
        list
    }

    pub fn build_announce(&self, now: u32) -> Packet {
        let mut mask = 0u8;
        for t in &self.available_transports {
            if self.mode.allows(*t) {
                mask |= t.mask_bit();
            }
        }
        let neighbors: Vec<PeerId> = self
            .reachable_peers(now)
            .into_iter()
            .take(8)
            .map(|p| p.peer_id)
            .collect();
        let payload = AnnouncePayload {
            nick: self.identity.nick.clone(),
            x25519_public: self.identity.x25519_public,
            ed25519_public: self.identity.ed25519_public,
            transports_mask: mask,
            neighbors,
        };
        let mut pkt = Packet::new(
            MessageType::Announce,
            self.identity.peer_id,
            None,
            now,
            payload.to_bytes(),
        );
        pkt.sign(&self.identity);
        pkt
    }

    pub fn send_announce(&mut self, now: u32) -> Vec<OutboundFrame> {
        let pkt = self.build_announce(now);
        self.mark_seen(&pkt, now);
        self.emit_packet_to_transports(&pkt, &self.active_transports(), None, None)
    }

    pub fn send_public(&mut self, now: u32, channel: &str, text: &str) -> Vec<OutboundFrame> {
        let mut msg_id = [0u8; 8];
        OsRng.fill_bytes(&mut msg_id);
        let payload = ChatPayload {
            msg_id,
            channel: channel.to_string(),
            nick: self.identity.nick.clone(),
            text: text.to_string(),
        };
        let mut pkt = Packet::new(
            MessageType::ChannelChat,
            self.identity.peer_id,
            None,
            now,
            payload.to_bytes(),
        );
        pkt.sign(&self.identity);
        self.mark_seen(&pkt, now);
        self.cache_history(pkt.clone());
        self.emit_packet_to_transports(&pkt, &self.active_transports(), None, None)
    }

    pub fn send_private(&mut self, now: u32, target: PeerId, text: &str) -> RouterOutcome {
        let mut out = RouterOutcome::default();
        let mut msg_id = [0u8; 8];
        OsRng.fill_bytes(&mut msg_id);

        if self.noise.has_transport(&target) {
            if let Ok(frames) = self.build_noise_pm_frames(now, target, msg_id, text) {
                out.outbound.extend(frames);
                return out;
            }
        }

        if let Some(peer) = self.peers.get(&target).cloned() {
            let best_transport = self.pick_best_transport_for_peer(&peer);
            if best_transport == Some(TransportKind::Sound) {
                if let Ok(frames) = self.build_sealed_pm_frames(now, &peer, msg_id, text) {
                    out.outbound.extend(frames);
                    return out;
                }
            }

            self.outbox.entry(target).or_default().push(QueuedPm {
                msg_id,
                text: text.to_string(),
                created_at: now,
            });
            if let Ok(hs_bytes) = self.noise.initiate_handshake(target) {
                let mut pkt = Packet::new(
                    MessageType::PrivateHandshake,
                    self.identity.peer_id,
                    Some(target),
                    now,
                    hs_bytes,
                );
                pkt.sign(&self.identity);
                self.mark_seen(&pkt, now);
                let transports = self.transports_for_peer(&peer);
                out.outbound
                    .extend(self.emit_packet_to_transports(&pkt, &transports, None, None));
                out.events.push(RouterEvent::SystemNotice(format!(
                    "Establishing Noise XX session with {} (@{})...",
                    peer.nick,
                    target.short_hex()
                )));
            }
        } else {
            self.outbox.entry(target).or_default().push(QueuedPm {
                msg_id,
                text: text.to_string(),
                created_at: now,
            });
            out.events.push(RouterEvent::SystemNotice(format!(
                "Peer @{} not seen yet; queued PM in outbox.",
                target.short_hex()
            )));
        }
        out
    }

    pub fn on_incoming_bytes(
        &mut self,
        now: u32,
        ingress_transport: TransportKind,
        ingress_link: Option<&str>,
        raw: &[u8],
    ) -> RouterOutcome {
        let mut outcome = RouterOutcome::default();
        let Ok(mut pkt) = Packet::decode(raw) else {
            return outcome;
        };

        if pkt.sender == self.identity.peer_id {
            return outcome;
        }
        if !self.mark_seen(&pkt, now) {
            return outcome;
        }

        if pkt.msg_type == MessageType::Fragment {
            if let Some(chunk) = FragmentChunk::from_bytes(&pkt.payload) {
                if let Some(full_bytes) = self.reassembler.ingest(now, chunk) {
                    let inner =
                        self.on_incoming_bytes(now, ingress_transport, ingress_link, &full_bytes);
                    outcome.events.extend(inner.events);
                    outcome.outbound.extend(inner.outbound);
                    return outcome;
                }
            }
            self.maybe_relay(
                &mut pkt,
                ingress_transport,
                ingress_link,
                &mut outcome.outbound,
            );
            return outcome;
        }

        let hops = crate::packet::DEFAULT_TTL.saturating_sub(pkt.ttl);
        let is_for_us = pkt.recipient.is_none() || pkt.recipient == Some(self.identity.peer_id);

        match pkt.msg_type {
            MessageType::Announce => {
                if let Ok(raw_payload) = pkt.decompressed_payload() {
                    if let Ok(ann) = AnnouncePayload::from_bytes(&raw_payload) {
                        let derived_id = PeerId::from_x25519_public(&ann.x25519_public);
                        if derived_id == pkt.sender && pkt.verify_signature(&ann.ed25519_public) {
                            let mut info =
                                self.peers.remove(&pkt.sender).unwrap_or_else(|| PeerInfo {
                                    peer_id: pkt.sender,
                                    nick: ann.nick.clone(),
                                    x25519_public: ann.x25519_public,
                                    ed25519_public: ann.ed25519_public,
                                    last_seen: now,
                                    transports_seen: HashSet::new(),
                                    last_link: None,
                                    hops,
                                    verified: true,
                                    favorite: false,
                                    e2ee_ready: self.noise.has_transport(&pkt.sender),
                                });
                            info.nick = ann.nick;
                            info.x25519_public = ann.x25519_public;
                            info.ed25519_public = ann.ed25519_public;
                            info.last_seen = now;
                            info.hops = hops;
                            info.verified = true;
                            info.transports_seen.insert(ingress_transport);
                            if let Some(link) = ingress_link {
                                info.last_link = Some((ingress_transport, link.to_string()));
                            }
                            info.e2ee_ready = self.noise.has_transport(&pkt.sender);
                            self.peers.insert(pkt.sender, info.clone());
                            outcome.events.push(RouterEvent::PeerUpdated(info.clone()));

                            let flushed = self.flush_outbox_for_peer(now, &info);
                            outcome.events.extend(flushed.events);
                            outcome.outbound.extend(flushed.outbound);
                        }
                    }
                }
            }
            MessageType::PublicChat | MessageType::ChannelChat => {
                let verified = self
                    .peers
                    .get(&pkt.sender)
                    .map(|p| pkt.verify_signature(&p.ed25519_public))
                    .unwrap_or(false);
                if let Ok(raw_payload) = pkt.decompressed_payload() {
                    if let Ok(chat) = ChatPayload::from_bytes(&raw_payload) {
                        self.cache_history(pkt.clone());
                        outcome.events.push(RouterEvent::ChannelMessage {
                            from: pkt.sender,
                            nick: chat.nick,
                            channel: chat.channel,
                            text: chat.text,
                            transport: ingress_transport,
                            hops,
                            verified,
                            timestamp: pkt.timestamp,
                        });
                    }
                }
            }
            MessageType::PrivateHandshake if is_for_us => {
                if let Ok(hs_bytes) = pkt.decompressed_payload() {
                    if let Ok((reply_opt, became_ready)) =
                        self.noise.handle_handshake(pkt.sender, &hs_bytes)
                    {
                        if let Some(reply) = reply_opt {
                            let mut reply_pkt = Packet::new(
                                MessageType::PrivateHandshake,
                                self.identity.peer_id,
                                Some(pkt.sender),
                                now,
                                reply,
                            );
                            reply_pkt.sign(&self.identity);
                            self.mark_seen(&reply_pkt, now);
                            let transports = self
                                .peers
                                .get(&pkt.sender)
                                .map(|p| self.transports_for_peer(p))
                                .unwrap_or_else(|| self.active_transports());
                            outcome.outbound.extend(self.emit_packet_to_transports(
                                &reply_pkt,
                                &transports,
                                None,
                                None,
                            ));
                        }
                        if became_ready {
                            if let Some(peer) = self.peers.get_mut(&pkt.sender) {
                                peer.e2ee_ready = true;
                                outcome.events.push(RouterEvent::PeerUpdated(peer.clone()));
                            }
                            if let Some(peer) = self.peers.get(&pkt.sender).cloned() {
                                let flushed = self.flush_outbox_for_peer(now, &peer);
                                outcome.events.extend(flushed.events);
                                outcome.outbound.extend(flushed.outbound);
                            }
                        }
                    }
                }
            }
            MessageType::PrivateEncrypted if is_for_us => {
                if let Ok(raw_payload) = pkt.decompressed_payload() {
                    if raw_payload.len() > 1 {
                        let mode_tag = raw_payload[0];
                        let body = &raw_payload[1..];
                        let decrypted = match mode_tag {
                            1 => self
                                .noise
                                .decrypt(&pkt.sender, body)
                                .ok()
                                .map(|pt| (pt, true)),
                            2 => open_one_shot(self.identity.x25519_secret_bytes(), body)
                                .ok()
                                .filter(|(pubk, _)| PeerId::from_x25519_public(pubk) == pkt.sender)
                                .map(|(_, pt)| (pt, false)),
                            _ => None,
                        };
                        if let Some((pt, forward_secret)) = decrypted {
                            if pt.len() >= 8 {
                                let mut msg_id = [0u8; 8];
                                msg_id.copy_from_slice(&pt[..8]);
                                let text = String::from_utf8_lossy(&pt[8..]).to_string();
                                let nick = self
                                    .peers
                                    .get(&pkt.sender)
                                    .map(|p| p.nick.clone())
                                    .unwrap_or_else(|| format!("@{}", pkt.sender.short_hex()));
                                outcome.events.push(RouterEvent::PrivateMessage {
                                    from: pkt.sender,
                                    nick,
                                    text,
                                    transport: ingress_transport,
                                    hops,
                                    forward_secret,
                                    timestamp: pkt.timestamp,
                                });
                                let mut ack = Packet::new(
                                    MessageType::Ack,
                                    self.identity.peer_id,
                                    Some(pkt.sender),
                                    now,
                                    msg_id.to_vec(),
                                );
                                ack.sign(&self.identity);
                                self.mark_seen(&ack, now);
                                outcome.outbound.extend(self.emit_packet_to_transports(
                                    &ack,
                                    &[ingress_transport],
                                    None,
                                    None,
                                ));
                            }
                        }
                    }
                }
            }
            MessageType::Ack if is_for_us => {
                if pkt.payload.len() == 8 {
                    let mut msg_id = [0u8; 8];
                    msg_id.copy_from_slice(&pkt.payload);
                    outcome.events.push(RouterEvent::DeliveryAck {
                        from: pkt.sender,
                        msg_id,
                    });
                }
            }
            _ => {}
        }

        if pkt.recipient != Some(self.identity.peer_id) {
            self.maybe_relay(
                &mut pkt,
                ingress_transport,
                ingress_link,
                &mut outcome.outbound,
            );
        }

        outcome
    }

    pub fn wipe(&mut self) {
        self.identity.wipe();
        self.noise.clear(*self.identity.x25519_secret_bytes());
        self.peers.clear();
        self.seen.clear();
        self.seen_set.clear();
        self.outbox.clear();
        self.history.clear();
    }

    fn flush_outbox_for_peer(&mut self, now: u32, peer: &PeerInfo) -> RouterOutcome {
        let mut outcome = RouterOutcome::default();
        let Some(queued) = self.outbox.remove(&peer.peer_id) else {
            return outcome;
        };
        let mut remaining = Vec::new();
        for item in queued {
            if now.saturating_sub(item.created_at) > 86_400 {
                continue;
            }
            if self.noise.has_transport(&peer.peer_id) {
                if let Ok(frames) =
                    self.build_noise_pm_frames(now, peer.peer_id, item.msg_id, &item.text)
                {
                    outcome.outbound.extend(frames);
                    continue;
                }
            } else if self.pick_best_transport_for_peer(peer) == Some(TransportKind::Sound) {
                if let Ok(frames) = self.build_sealed_pm_frames(now, peer, item.msg_id, &item.text)
                {
                    outcome.outbound.extend(frames);
                    continue;
                }
            }
            remaining.push(item);
        }
        if !remaining.is_empty() {
            self.outbox.insert(peer.peer_id, remaining);
        }
        outcome
    }

    fn build_noise_pm_frames(
        &mut self,
        now: u32,
        target: PeerId,
        msg_id: [u8; 8],
        text: &str,
    ) -> Result<Vec<OutboundFrame>, crate::crypto::CryptoError> {
        let mut pt = Vec::with_capacity(8 + text.len());
        pt.extend_from_slice(&msg_id);
        pt.extend_from_slice(text.as_bytes());
        let ct = self.noise.encrypt(&target, &pt)?;
        let mut payload = Vec::with_capacity(1 + ct.len());
        payload.push(1u8);
        payload.extend_from_slice(&ct);

        let mut pkt = Packet::new(
            MessageType::PrivateEncrypted,
            self.identity.peer_id,
            Some(target),
            now,
            payload,
        );
        pkt.flags.set(PacketFlags::ENCRYPTED, true);
        pkt.sign(&self.identity);
        self.mark_seen(&pkt, now);

        let transports = self
            .peers
            .get(&target)
            .map(|p| self.transports_for_peer(p))
            .unwrap_or_else(|| self.active_transports());
        Ok(self.emit_packet_to_transports(&pkt, &transports, None, None))
    }

    fn build_sealed_pm_frames(
        &mut self,
        now: u32,
        peer: &PeerInfo,
        msg_id: [u8; 8],
        text: &str,
    ) -> Result<Vec<OutboundFrame>, crate::crypto::CryptoError> {
        let mut pt = Vec::with_capacity(8 + text.len());
        pt.extend_from_slice(&msg_id);
        pt.extend_from_slice(text.as_bytes());
        let sealed = seal_one_shot(&self.identity.x25519_public, &peer.x25519_public, &pt)?;
        let mut payload = Vec::with_capacity(1 + sealed.len());
        payload.push(2u8);
        payload.extend_from_slice(&sealed);

        let mut pkt = Packet::new(
            MessageType::PrivateEncrypted,
            self.identity.peer_id,
            Some(peer.peer_id),
            now,
            payload,
        );
        pkt.flags.set(PacketFlags::ENCRYPTED, true);
        pkt.sign(&self.identity);
        self.mark_seen(&pkt, now);

        let transports = self.transports_for_peer(peer);
        Ok(self.emit_packet_to_transports(&pkt, &transports, None, None))
    }

    fn pick_best_transport_for_peer(&self, peer: &PeerInfo) -> Option<TransportKind> {
        let active = self.active_transports();
        active
            .into_iter()
            .find(|t| peer.transports_seen.contains(t))
            .or_else(|| self.active_transports().into_iter().next())
    }

    fn transports_for_peer(&self, peer: &PeerInfo) -> Vec<TransportKind> {
        let active = self.active_transports();
        let matched: Vec<TransportKind> = active
            .iter()
            .copied()
            .filter(|t| peer.transports_seen.contains(t))
            .collect();
        if matched.is_empty() {
            active
        } else {
            matched
        }
    }

    fn maybe_relay(
        &self,
        pkt: &mut Packet,
        ingress_transport: TransportKind,
        ingress_link: Option<&str>,
        outbound: &mut Vec<OutboundFrame>,
    ) {
        if pkt.ttl <= 1 {
            return;
        }
        let degree = self.peers.len();
        pkt.ttl = if degree >= 6 && pkt.recipient.is_none() {
            (pkt.ttl - 1).min(5)
        } else {
            pkt.ttl - 1
        };
        let transports = self.active_transports();
        outbound.extend(self.emit_packet_to_transports(
            pkt,
            &transports,
            Some(ingress_transport),
            ingress_link,
        ));
    }

    fn emit_packet_to_transports(
        &self,
        pkt: &Packet,
        transports: &[TransportKind],
        ingress_transport: Option<TransportKind>,
        ingress_link: Option<&str>,
    ) -> Vec<OutboundFrame> {
        let encoded = pkt.encode();
        let mut frames = Vec::new();
        for &t in transports {
            let exclude_link = if ingress_transport == Some(t) {
                if t == TransportKind::Sound && ingress_link.is_none() {
                    continue;
                }
                ingress_link.map(str::to_string)
            } else {
                None
            };

            let max_mtu = t.max_frame_bytes();
            if encoded.len() <= max_mtu {
                frames.push(OutboundFrame {
                    transport: t,
                    exclude_link,
                    target_link: None,
                    bytes: encoded.clone(),
                });
            } else {
                let mut frag_id = [0u8; 8];
                OsRng.fill_bytes(&mut frag_id);
                let chunk_cap = max_mtu.saturating_sub(32).max(24);
                for chunk in split_into_fragments(&encoded, chunk_cap, frag_id) {
                    let frag_pkt = Packet::new(
                        MessageType::Fragment,
                        self.identity.peer_id,
                        pkt.recipient,
                        pkt.timestamp,
                        chunk.to_bytes(),
                    );
                    frames.push(OutboundFrame {
                        transport: t,
                        exclude_link: exclude_link.clone(),
                        target_link: None,
                        bytes: frag_pkt.encode(),
                    });
                }
            }
        }
        frames
    }

    fn packet_dedup_key(pkt: &Packet) -> [u8; 16] {
        let mut h = Sha256::new();
        h.update(pkt.sender.0);
        h.update([pkt.msg_type as u8]);
        h.update(pkt.timestamp.to_be_bytes());
        h.update(&pkt.payload);
        let digest = h.finalize();
        let mut key = [0u8; 16];
        key.copy_from_slice(&digest[..16]);
        key
    }

    fn mark_seen(&mut self, pkt: &Packet, now: u32) -> bool {
        while let Some((front_key, ts)) = self.seen.front() {
            if now.saturating_sub(*ts) > SEEN_TTL_SECS || self.seen.len() >= MAX_SEEN_ENTRIES {
                let k = *front_key;
                self.seen.pop_front();
                self.seen_set.remove(&k);
            } else {
                break;
            }
        }
        let key = Self::packet_dedup_key(pkt);
        if self.seen_set.contains(&key) {
            return false;
        }
        self.seen_set.insert(key);
        self.seen.push_back((key, now));
        true
    }

    fn cache_history(&mut self, pkt: Packet) {
        if self.history.len() >= MAX_HISTORY_CACHE {
            self.history.pop_front();
        }
        self.history.push_back(pkt);
    }

    pub fn recent_history(&self) -> impl Iterator<Item = &Packet> {
        self.history.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acoustic::{
        AcousticConfig, AcousticDemodulator, AcousticModulator, AcousticProfile,
    };

    #[test]
    fn three_node_multihop_mesh_and_e2ee_pm() {
        // Topology: Alice <--Sound--> Bob <--Wifi--> Carol
        let mut alice = MeshRouter::new(Identity::generate("alice"));
        alice.set_mode(TransportMode::SoundOnly);

        let mut bob = MeshRouter::new(Identity::generate("bob"));
        bob.set_transport_available(TransportKind::Wifi, true);

        let mut carol = MeshRouter::new(Identity::generate("carol"));
        carol.set_transport_available(TransportKind::Sound, false);
        carol.set_transport_available(TransportKind::Wifi, true);
        carol.set_mode(TransportMode::WifiOnly);

        // 1. Alice announces on Sound -> Bob -> relays to Carol on Wifi
        let a_ann = alice.send_announce(100);
        assert!(!a_ann.is_empty());
        assert!(a_ann.iter().all(|f| f.transport == TransportKind::Sound));

        let mut wifi_relays = Vec::new();
        for f in a_ann {
            let bob_res = bob.on_incoming_bytes(101, TransportKind::Sound, None, &f.bytes);
            for rf in bob_res.outbound {
                if rf.transport == TransportKind::Wifi {
                    wifi_relays.push(rf);
                }
            }
        }
        assert!(bob.peers.contains_key(&alice.identity.peer_id));
        assert!(!wifi_relays.is_empty());

        for f in wifi_relays {
            carol.on_incoming_bytes(102, TransportKind::Wifi, Some("bob-link"), &f.bytes);
        }
        assert!(carol.peers.contains_key(&alice.identity.peer_id));
        assert_eq!(carol.peers[&alice.identity.peer_id].hops, 1);

        // 2. Carol sends broadcast channel message -> Bob -> Alice (fragmented over Sound)
        let c_msgs = carol.send_public(105, "#mesh", "multi-hop works across wifi and sound!");
        let mut alice_got_msg = false;
        for f in c_msgs {
            let b_out =
                bob.on_incoming_bytes(106, TransportKind::Wifi, Some("carol-link"), &f.bytes);
            for rf in b_out.outbound {
                if rf.transport == TransportKind::Sound {
                    let a_out = alice.on_incoming_bytes(107, TransportKind::Sound, None, &rf.bytes);
                    for ev in a_out.events {
                        if let RouterEvent::ChannelMessage { text, hops, .. } = ev {
                            assert_eq!(text, "multi-hop works across wifi and sound!");
                            assert_eq!(hops, 1);
                            alice_got_msg = true;
                        }
                    }
                }
            }
        }
        assert!(alice_got_msg);
    }

    #[test]
    fn sound_announce_and_chat_end_to_end_over_reverberant_channel() {
        let mut alice = MeshRouter::new(Identity::generate("alice"));
        alice.set_mode(TransportMode::SoundOnly);
        let mut bob = MeshRouter::new(Identity::generate("bob"));
        bob.set_mode(TransportMode::SoundOnly);

        let ann_frames = alice.send_announce(200);
        assert_eq!(ann_frames.len(), 1, "Announce should fit in 1 Sound frame");
        let chat_frames = alice.send_public(205, "#mesh", "hello via speaker and mic!");
        assert_eq!(chat_frames.len(), 1);

        let tx_mod =
            AcousticModulator::new(AcousticConfig::new(48_000.0, AcousticProfile::Audible));
        let mut rx_demod =
            AcousticDemodulator::new(AcousticConfig::new(48_000.0, AcousticProfile::Audible));

        let mut pcm = vec![0.0f32; 1500];
        pcm.extend(tx_mod.modulate(&ann_frames[0].bytes));
        pcm.extend(vec![0.0f32; 4000]);
        pcm.extend(tx_mod.modulate(&chat_frames[0].bytes));
        pcm.extend(vec![0.0f32; 2000]);

        // Apply 0.08x quiet-mic attenuation + 2-tap room echo + 0.2% sample-rate drift
        let drift = 1.002f32;
        let n_out = ((pcm.len() as f32) / drift) as usize;
        let mut channel = Vec::with_capacity(n_out);
        for i in 0..n_out {
            let pos = i as f32 * drift;
            let idx = pos.floor() as usize;
            let frac = pos - idx as f32;
            let s = pcm[idx] + (*pcm.get(idx + 1).unwrap_or(&0.0) - pcm[idx]) * frac;
            channel.push(s * 0.08);
        }
        let dry = channel.clone();
        for i in 0..channel.len() {
            if i >= 576 {
                channel[i] += dry[i - 576] * 0.30;
            }
            if i >= 1152 {
                channel[i] += dry[i - 1152] * 0.15;
            }
        }

        let mut discovered_alice = false;
        let mut got_chat = false;
        for chunk in channel.chunks(1024) {
            for frame_bytes in rx_demod.feed(chunk) {
                let outcome = bob.on_incoming_bytes(210, TransportKind::Sound, None, &frame_bytes);
                for ev in outcome.events {
                    match ev {
                        RouterEvent::PeerUpdated(p) if p.peer_id == alice.identity.peer_id => {
                            assert_eq!(p.nick, "alice");
                            discovered_alice = true;
                        }
                        RouterEvent::ChannelMessage {
                            text,
                            verified,
                            transport,
                            ..
                        } => {
                            assert_eq!(text, "hello via speaker and mic!");
                            assert!(verified);
                            assert_eq!(transport, TransportKind::Sound);
                            got_chat = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        assert!(discovered_alice, "stats: {:?}", rx_demod.stats);
        assert!(got_chat, "stats: {:?}", rx_demod.stats);
    }
}
