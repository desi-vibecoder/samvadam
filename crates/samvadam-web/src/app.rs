use crate::sdp_codec::decode_signal;
use crate::storage::{load_or_create_identity, save_identity, wipe_storage};
use leptos::prelude::*;
use samvadam_core::acoustic::{
    AcousticConfig, AcousticModulator, AcousticProfile, DualAcousticDemodulator, SoundTxQueue,
};
use samvadam_core::fragment::{FragmentChunk, Reassembler};
use samvadam_core::{
    parse_input, IrcCommand, MeshRouter, OutboundFrame, PeerId, PeerInfo, RouterEvent,
    TransportKind, TransportMode, HELP_TEXT,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

#[cfg(target_arch = "wasm32")]
use crate::js_bridge;
#[cfg(target_arch = "wasm32")]
use crate::sdp_codec::{encode_signal, render_qr_svg};
#[cfg(target_arch = "wasm32")]
use samvadam_core::fragment::{content_frag_id, split_into_fragments};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;

#[derive(Clone, Debug, PartialEq)]
pub struct UiMessage {
    pub id: u64,
    pub time: String,
    pub sender: String,
    pub channel: String,
    pub text: String,
    pub transport_tag: String,
    pub hops: u8,
    pub verified: bool,
    pub is_pm: bool,
    pub is_system: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UiPeer {
    pub peer_id: PeerId,
    pub hex_id: String,
    pub short_id: String,
    pub nick: String,
    pub transports: Vec<String>,
    pub hops: u8,
    pub e2ee_ready: bool,
}

impl From<&PeerInfo> for UiPeer {
    fn from(p: &PeerInfo) -> Self {
        let mut transports: Vec<String> = p
            .transports_seen
            .iter()
            .map(|t| t.short_tag().to_string())
            .collect();
        transports.sort();
        Self {
            peer_id: p.peer_id,
            hex_id: p.peer_id.to_hex(),
            short_id: p.peer_id.short_hex(),
            nick: p.nick.clone(),
            transports,
            hops: p.hops,
            e2ee_ready: p.e2ee_ready,
        }
    }
}

fn now_secs() -> u32 {
    #[cfg(target_arch = "wasm32")]
    {
        (js_sys::Date::now() / 1000.0) as u32
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0)
    }
}

fn format_clock(ts: u32) -> String {
    let secs = ts % 86_400;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// How often to announce ourselves. Over sound one announce lasts 4 to 10 s, so it is rare.
#[cfg(target_arch = "wasm32")]
const RADIO_ANNOUNCE_SECS: u32 = 30;
#[cfg(target_arch = "wasm32")]
const SOUND_ANNOUNCE_SECS: u32 = 240;
/// While nobody has been found yet, the first announce may simply have been missed.
#[cfg(target_arch = "wasm32")]
const SOUND_ANNOUNCE_ALONE_SECS: u32 = 60;
/// Do not answer the same peer's sound announce more often than this.
const ANNOUNCE_REPLY_SECS: u32 = 120;

#[derive(Clone)]
struct EngineHandles {
    router: Arc<Mutex<MeshRouter>>,
    demod: Arc<Mutex<DualAcousticDemodulator>>,
    sound_queue: Arc<Mutex<SoundTxQueue>>,
    announce_replies: Arc<Mutex<HashMap<PeerId, u32>>>,
    sdp_reassembler: Arc<Mutex<Reassembler>>,
    known_peers: Arc<Mutex<HashSet<PeerId>>>,
    audio_profile: RwSignal<AcousticProfile>,
    sample_rate: RwSignal<f32>,
    messages: RwSignal<Vec<UiMessage>>,
    peers: RwSignal<Vec<UiPeer>>,
    next_msg_id: RwSignal<u64>,
    mode: RwSignal<TransportMode>,
    active_channel: RwSignal<String>,
    my_nick: RwSignal<String>,
    my_peer_id: RwSignal<String>,
    audio_level: RwSignal<f32>,
    mic_listening: RwSignal<bool>,
    sound_status: RwSignal<String>,
    wifi_peers_count: RwSignal<u32>,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    wifi_ws_status: RwSignal<String>,
    ble_status: RwSignal<String>,
    pairing_status: RwSignal<String>,
    remote_token_input: RwSignal<String>,
    #[cfg(target_arch = "wasm32")]
    ws: StoredValue<Option<web_sys::WebSocket>, LocalStorage>,
}

impl EngineHandles {
    fn push_system(&self, text: impl Into<String>) {
        let id = self.next_msg_id.get_untracked();
        self.next_msg_id.set(id + 1);
        let ts = now_secs();
        let ch = self.active_channel.get_untracked();
        let msg = UiMessage {
            id,
            time: format_clock(ts),
            sender: "*".into(),
            channel: ch,
            text: text.into(),
            transport_tag: "SYS".into(),
            hops: 0,
            verified: true,
            is_pm: false,
            is_system: true,
        };
        self.messages.update(|list| {
            if list.len() > 400 {
                list.remove(0);
            }
            list.push(msg);
        });
    }

    fn sync_peers(&self) {
        let now = now_secs();
        let router = self.router.lock().unwrap();
        let ui_peers: Vec<UiPeer> = router
            .reachable_peers(now)
            .into_iter()
            .map(UiPeer::from)
            .collect();
        self.peers.set(ui_peers);
    }

    fn apply_outcome(&self, outcome: samvadam_core::RouterOutcome) {
        for ev in outcome.events {
            match ev {
                RouterEvent::PeerUpdated(peer) => {
                    let is_new = self.known_peers.lock().unwrap().insert(peer.peer_id);
                    self.sync_peers();
                    if is_new {
                        let via: Vec<&str> =
                            peer.transports_seen.iter().map(|t| t.short_tag()).collect();
                        self.push_system(format!(
                            "Discovered peer {}@{} via [{}] ({} hops)",
                            peer.nick,
                            peer.peer_id.short_hex(),
                            via.join(","),
                            peer.hops
                        ));
                    }
                    self.answer_sound_announce(&peer);
                }
                RouterEvent::ChannelMessage {
                    from,
                    nick,
                    channel,
                    text,
                    transport,
                    hops,
                    verified,
                    timestamp,
                } => {
                    let id = self.next_msg_id.get_untracked();
                    self.next_msg_id.set(id + 1);
                    self.messages.update(|list| {
                        if list.len() > 400 {
                            list.remove(0);
                        }
                        list.push(UiMessage {
                            id,
                            time: format_clock(timestamp),
                            sender: format!("{nick}@{}", from.short_hex()),
                            channel,
                            text,
                            transport_tag: transport.short_tag().into(),
                            hops,
                            verified,
                            is_pm: false,
                            is_system: false,
                        });
                    });
                    self.sync_peers();
                }
                RouterEvent::PrivateMessage {
                    from,
                    nick,
                    text,
                    transport,
                    hops,
                    forward_secret,
                    timestamp,
                } => {
                    let id = self.next_msg_id.get_untracked();
                    self.next_msg_id.set(id + 1);
                    let sec = if forward_secret { "FS" } else { "E2EE" };
                    let ch = self.active_channel.get_untracked();
                    self.messages.update(|list| {
                        list.push(UiMessage {
                            id,
                            time: format_clock(timestamp),
                            sender: format!("[PM:{sec}] {nick}@{}", from.short_hex()),
                            channel: ch,
                            text,
                            transport_tag: transport.short_tag().into(),
                            hops,
                            verified: true,
                            is_pm: true,
                            is_system: false,
                        });
                    });
                }
                RouterEvent::DeliveryAck { from, .. } => {
                    self.push_system(format!("Delivered encrypted PM to @{}", from.short_hex()));
                }
                RouterEvent::SystemNotice(msg) => self.push_system(msg),
            }
        }
        self.dispatch_outbound(outcome.outbound);
    }

    /// A peer heard over sound that does not know us yet gets our announce back, so one press of
    /// Announce is enough for both sides.
    fn answer_sound_announce(&self, peer: &PeerInfo) {
        if peer.knows_us || !peer.transports_seen.contains(&TransportKind::Sound) {
            return;
        }
        let now = now_secs();
        {
            let mut replies = self.announce_replies.lock().unwrap();
            if let Some(last) = replies.get(&peer.peer_id) {
                if now.saturating_sub(*last) < ANNOUNCE_REPLY_SECS {
                    return;
                }
            }
            replies.insert(peer.peer_id, now);
        }
        self.send_announce_on(&[TransportKind::Sound]);
    }

    /// Plays the next queued sound frame when the channel is free. Runs on a timer.
    #[cfg(target_arch = "wasm32")]
    fn pump_sound(&self) {
        let now_ms = js_sys::Date::now();
        let receiving =
            self.mic_listening.get_untracked() && self.demod.lock().unwrap().is_receiving();
        let (frame, waiting, sending, playing) = {
            let mut q = self.sound_queue.lock().unwrap();
            let frame = q.poll(now_ms, receiving, js_sys::Math::random() * 700.0);
            let playing = q.is_playing(now_ms);
            (frame, q.len(), !q.is_empty() || playing, playing)
        };
        if let Some(bytes) = frame {
            let sr = js_bridge::audio_sample_rate();
            self.sample_rate.set(sr);
            let profile = self.audio_profile.get_untracked();
            let pcm = AcousticModulator::new(AcousticConfig::new(sr, profile)).modulate(&bytes);
            let secs = pcm.len() as f64 / sr as f64;
            self.demod.lock().unwrap().reset();
            js_bridge::play_audio_pcm(&pcm, sr);
            self.sound_queue
                .lock()
                .unwrap()
                .sent_until(now_ms + secs * 1000.0, js_sys::Math::random() * 2000.0);
            let more = if waiting > 0 {
                format!(", {waiting} waiting")
            } else {
                String::new()
            };
            self.sound_status
                .set(format!("TX {}B ({secs:.1}s{more})", bytes.len()));
        } else if waiting > 0 && !playing {
            let reason = if receiving {
                "channel busy"
            } else {
                "waiting gap"
            };
            let msg = format!("TX queued ({waiting}, {reason})");
            if self.sound_status.get_untracked() != msg {
                self.sound_status.set(msg);
            }
        }

        // Count the wait for a confirmation from the end of our own sending.
        let now = now_secs();
        if sending {
            self.router.lock().unwrap().hold_resends(now);
        } else if !receiving {
            let outcome = self.router.lock().unwrap().poll_resends(now);
            self.apply_outcome(outcome);
        }
    }

    /// `keep` reconnects by itself, for a page that came from the relay in the first place.
    #[cfg(target_arch = "wasm32")]
    fn connect_relay(&self, url: String, keep: bool) {
        let status = self.wifi_ws_status;
        if js_bridge::ws_blocked_by_https(&url) {
            let page = js_bridge::open_node_page(&url);
            status.set(format!(
                "browsers block this from an https page, chat at {page} instead"
            ));
            return;
        }
        let Ok(ws) = web_sys::WebSocket::new(&url) else {
            status.set("Invalid WebSocket URL".into());
            return;
        };
        ws.set_binary_type(web_sys::BinaryType::Arraybuffer);

        let h = self.clone();
        let on_open = Closure::wrap(Box::new(move |_: web_sys::Event| {
            status.set("Relay connected".into());
            h.router
                .lock()
                .unwrap()
                .set_transport_available(TransportKind::Wifi, true);
            h.send_announce_on(&[TransportKind::Wifi]);
        }) as Box<dyn FnMut(web_sys::Event)>);
        ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        on_open.forget();

        let h = self.clone();
        let on_msg = Closure::wrap(Box::new(move |ev: web_sys::MessageEvent| {
            if let Ok(ab) = ev.data().dyn_into::<js_sys::ArrayBuffer>() {
                let arr = js_sys::Uint8Array::new(&ab);
                h.on_rx_bytes(TransportKind::Wifi, Some("ws-relay"), &arr.to_vec());
            }
        }) as Box<dyn FnMut(web_sys::MessageEvent)>);
        ws.set_onmessage(Some(on_msg.as_ref().unchecked_ref()));
        on_msg.forget();

        let h = self.clone();
        let on_close = Closure::wrap(Box::new(move |_: web_sys::CloseEvent| {
            if h.wifi_peers_count.get_untracked() == 0 {
                h.router
                    .lock()
                    .unwrap()
                    .set_transport_available(TransportKind::Wifi, false);
            }
            if keep {
                status.set("Relay closed, trying again".into());
                let (h, url) = (h.clone(), url.clone());
                set_timeout(
                    move || h.connect_relay(url, true),
                    std::time::Duration::from_secs(3),
                );
            } else {
                status.set("Relay closed".into());
            }
        }) as Box<dyn FnMut(web_sys::CloseEvent)>);
        ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        on_close.forget();

        self.ws.set_value(Some(ws));
    }

    #[cfg(target_arch = "wasm32")]
    fn on_rtc_status(&self, msg: &str) {
        if msg == "failed" {
            self.pairing_status.set(
                "Could not connect. Check that both devices are on the same hotspot, then create a new code.".into(),
            );
            return;
        }
        let Some(n) = msg
            .strip_prefix("open:")
            .and_then(|v| v.parse::<u32>().ok())
        else {
            return;
        };
        let before = self.wifi_peers_count.get_untracked();
        self.wifi_peers_count.set(n);
        self.router
            .lock()
            .unwrap()
            .set_transport_available(TransportKind::Wifi, n > 0);
        if n > before {
            self.pairing_status
                .set(format!("Connected over Wi-Fi! ({n} direct)"));
            self.send_announce_on(&[TransportKind::Wifi]);
        } else if n < before {
            self.pairing_status
                .set(format!("A Wi-Fi peer disconnected ({n} left)."));
        }
    }

    fn dispatch_outbound(&self, frames: Vec<OutboundFrame>) {
        if frames.is_empty() {
            return;
        }
        for frame in frames {
            match frame.transport {
                TransportKind::Sound => {
                    #[cfg(target_arch = "wasm32")]
                    let _ = js_bridge::audio_sample_rate();
                    self.sound_queue.lock().unwrap().push(frame.bytes);
                }
                TransportKind::Wifi => {
                    #[cfg(target_arch = "wasm32")]
                    {
                        let _ = js_bridge::webrtc_broadcast(&frame.bytes);
                        self.ws.with_value(|opt| {
                            if let Some(ws) = opt {
                                if ws.ready_state() == web_sys::WebSocket::OPEN {
                                    let _ = ws.send_with_u8_array(&frame.bytes);
                                }
                            }
                        });
                    }
                }
                TransportKind::Bluetooth => {
                    #[cfg(target_arch = "wasm32")]
                    {
                        let bytes = frame.bytes.clone();
                        wasm_bindgen_futures::spawn_local(async move {
                            let _ = wasm_bindgen_futures::JsFuture::from(js_bridge::ble_broadcast(
                                &bytes,
                            ))
                            .await;
                        });
                    }
                }
            }
        }
    }

    fn on_rx_bytes(&self, transport: TransportKind, link: Option<&str>, data: &[u8]) {
        if transport == TransportKind::Sound && data.len() > 2 && data[0] == 0x53 && data[1] == 0x57
        {
            if let Some(chunk) = FragmentChunk::from_bytes(&data[2..]) {
                if let Some(full) = self
                    .sdp_reassembler
                    .lock()
                    .unwrap()
                    .ingest(now_secs(), chunk)
                {
                    if let Ok(token) = String::from_utf8(full) {
                        self.remote_token_input.set(token);
                        self.pairing_status.set(
                            "Received Wi-Fi pairing token via Sound! Click Accept Token.".into(),
                        );
                        self.push_system("Decoded Wi-Fi WebRTC pairing token from speaker/mic!");
                    }
                }
            }
            return;
        }

        let outcome = {
            let mut r = self.router.lock().unwrap();
            r.set_transport_available(transport, true);
            r.on_incoming_bytes(now_secs(), transport, link, data)
        };
        self.apply_outcome(outcome);
    }

    fn send_announce(&self) {
        let frames = self.router.lock().unwrap().send_announce(now_secs());
        self.dispatch_outbound(frames);
    }

    fn send_announce_on(&self, kinds: &[TransportKind]) {
        let frames = self
            .router
            .lock()
            .unwrap()
            .send_announce_on(now_secs(), kinds);
        self.dispatch_outbound(frames);
    }

    fn set_mode(&self, new_mode: TransportMode) {
        if !new_mode.allows(TransportKind::Sound) {
            self.sound_queue.lock().unwrap().clear();
        }
        self.router.lock().unwrap().set_mode(new_mode);
        self.mode.set(new_mode);
        self.push_system(format!("Switched transport mode -> {}", new_mode.label()));
    }

    fn execute_wipe(&self) {
        wipe_storage();
        {
            let mut r = self.router.lock().unwrap();
            r.wipe();
            save_identity(&r.identity);
            self.my_nick.set(r.identity.nick.clone());
            self.my_peer_id.set(r.identity.peer_id.short_hex());
        }
        self.known_peers.lock().unwrap().clear();
        self.sound_queue.lock().unwrap().clear();
        self.announce_replies.lock().unwrap().clear();
        self.messages.set(Vec::new());
        self.peers.set(Vec::new());
        self.push_system("PANIC WIPE COMPLETE: keys, peers, and history destroyed.");
    }

    fn chirp_token(&self, tok: &str) {
        if tok.is_empty() {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let sr = js_bridge::audio_sample_rate();
            let prof = self.audio_profile.get_untracked();
            let modulator = AcousticModulator::new(AcousticConfig::new(sr, prof));
            let mut secs = 0.0;
            // The slower profiles lose long frames more easily, and a lost one is sent whole.
            let size = if prof == AcousticProfile::Fast {
                160
            } else {
                70
            };
            for chunk in split_into_fragments(tok.as_bytes(), size, content_frag_id(tok.as_bytes()))
            {
                let mut frame = vec![0x53u8, 0x57u8];
                frame.extend_from_slice(&chunk.to_bytes());
                secs += modulator.modulate(&frame).len() as f32 / sr + 0.4;
                self.sound_queue.lock().unwrap().push(frame);
            }
            self.pairing_status.set(format!(
                "Sending the code by sound, about {secs:.0} seconds. Keep both devices close, with the other mic on."
            ));
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = tok;
    }
}

#[component]
pub fn App() -> impl IntoView {
    let identity = load_or_create_identity();
    let initial_nick = identity.nick.clone();
    let initial_peer = identity.peer_id.short_hex();
    let router = Arc::new(Mutex::new(MeshRouter::new(identity)));

    let mode = RwSignal::new(TransportMode::Auto);
    let active_channel = RwSignal::new("#mesh".to_string());
    let messages = RwSignal::new(Vec::<UiMessage>::new());
    let peers = RwSignal::new(Vec::<UiPeer>::new());
    let next_msg_id = RwSignal::new(1u64);
    let my_nick = RwSignal::new(initial_nick);
    let my_peer_id = RwSignal::new(initial_peer);
    let audio_profile = RwSignal::new(AcousticProfile::Fast);
    let sample_rate = RwSignal::new(48_000.0f32);
    let audio_level = RwSignal::new(0.0f32);
    let mic_listening = RwSignal::new(false);
    let sound_status = RwSignal::new("Mic idle".to_string());
    let wifi_peers_count = RwSignal::new(0u32);
    let wifi_ws_url = RwSignal::new("ws://192.168.43.1:8765/ws".to_string());
    let wifi_ws_status = RwSignal::new("Disconnected".to_string());
    let ble_supported = RwSignal::new(false);
    let ble_status = RwSignal::new("Not connected".to_string());
    let show_wifi_modal = RwSignal::new(false);
    let offer_token = RwSignal::new(String::new());
    let offer_qr_svg = RwSignal::new(String::new());
    let answer_token = RwSignal::new(String::new());
    let answer_qr_svg = RwSignal::new(String::new());
    let remote_token_input = RwSignal::new(String::new());
    let pairing_status =
        RwSignal::new("Host a hotspot or join one, then create or accept a token.".to_string());
    let input_text = RwSignal::new(String::new());
    let wipe_taps = RwSignal::new(0u8);
    let dm_target = RwSignal::new(Option::<PeerId>::None);

    #[cfg(target_arch = "wasm32")]
    ble_supported.set(js_bridge::ble_is_supported());

    let demod = Arc::new(Mutex::new(DualAcousticDemodulator::new(48_000.0)));

    let handles = EngineHandles {
        router,
        demod,
        sound_queue: Arc::new(Mutex::new(SoundTxQueue::default())),
        announce_replies: Arc::new(Mutex::new(HashMap::new())),
        sdp_reassembler: Arc::new(Mutex::new(Reassembler::default())),
        known_peers: Arc::new(Mutex::new(HashSet::new())),
        audio_profile,
        sample_rate,
        messages,
        peers,
        next_msg_id,
        mode,
        active_channel,
        my_nick,
        my_peer_id,
        audio_level,
        mic_listening,
        sound_status,
        wifi_peers_count,
        wifi_ws_status,
        ble_status,
        pairing_status,
        remote_token_input,
        #[cfg(target_arch = "wasm32")]
        ws: StoredValue::new_local(None),
    };

    handles.push_system("Welcome to Samvadam — bitchat-inspired multi-transport mesh.");
    handles.push_system("Switch anytime between Sound (speaker/mic), Wi-Fi (hotspot WebRTC/relay), and Bluetooth (BLE). Type /help for IRC commands.");

    let engine = StoredValue::new(handles.clone());

    #[cfg(target_arch = "wasm32")]
    {
        let h = handles.clone();
        set_interval(
            move || h.pump_sound(),
            std::time::Duration::from_millis(100),
        );
        let h = handles.clone();
        set_interval(
            move || h.send_announce_on(&[TransportKind::Wifi, TransportKind::Bluetooth]),
            std::time::Duration::from_secs(RADIO_ANNOUNCE_SECS as u64),
        );
        let h = handles.clone();
        set_interval(
            {
                let rounds = std::cell::Cell::new(0u32);
                move || {
                    rounds.set(rounds.get() + 1);
                    let due = rounds.get() % (SOUND_ANNOUNCE_SECS / SOUND_ANNOUNCE_ALONE_SECS) == 0;
                    if (due || h.peers.get_untracked().is_empty())
                        && h.mic_listening.get_untracked()
                        && h.sound_queue.lock().unwrap().is_empty()
                    {
                        h.send_announce_on(&[TransportKind::Sound]);
                    }
                }
            },
            std::time::Duration::from_secs(SOUND_ANNOUNCE_ALONE_SECS as u64),
        );
    }

    let toggle_mic = move |_| {
        let h_mic = engine.get_value();
        #[cfg(target_arch = "wasm32")]
        {
            if h_mic.mic_listening.get_untracked() {
                js_bridge::stop_audio_input();
                h_mic.mic_listening.set(false);
                h_mic.audio_level.set(0.0);
                h_mic.sound_status.set("Mic stopped".into());
                return;
            }
            let sr = js_bridge::audio_sample_rate();
            h_mic.sample_rate.set(sr);
            *h_mic.demod.lock().unwrap() = DualAcousticDemodulator::new(sr);

            let h_samples = h_mic.clone();
            let last_ev = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
            let on_samples = Closure::wrap(Box::new(move |arr: js_sys::Float32Array| {
                let vec = arr.to_vec();
                let (frames, status_update) = {
                    let mut d = h_samples.demod.lock().unwrap();
                    let f = d.feed(&vec);
                    h_samples.audio_level.set(d.last_signal_level);
                    let summary = d.stats_summary().unwrap_or_default();
                    let changed = !summary.is_empty() && *last_ev.borrow() != summary;
                    if changed {
                        *last_ev.borrow_mut() = summary.clone();
                    }
                    (f, if changed { Some(summary) } else { None })
                };
                if let Some(st) = status_update {
                    h_samples.sound_status.set(st);
                }
                for frame in frames {
                    h_samples.on_rx_bytes(TransportKind::Sound, None, &frame);
                }
            }) as Box<dyn FnMut(js_sys::Float32Array)>);

            let h_stat = h_mic.clone();
            let on_status = Closure::wrap(Box::new(move |msg: String| {
                h_stat.sound_status.set(msg);
            }) as Box<dyn FnMut(String)>);

            let h_flag = h_mic.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let prom = js_bridge::start_audio_input(
                    on_samples.as_ref().unchecked_ref(),
                    on_status.as_ref().unchecked_ref(),
                );
                on_samples.forget();
                on_status.forget();
                if let Ok(val) = wasm_bindgen_futures::JsFuture::from(prom).await {
                    if val.as_bool().unwrap_or(false) {
                        h_flag.mic_listening.set(true);
                        // Setting a nickname just before already queued one.
                        if h_flag.sound_queue.lock().unwrap().is_empty() {
                            h_flag.send_announce_on(&[TransportKind::Sound]);
                        }
                    }
                }
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = h_mic;
    };

    let toggle_audio_profile = move |_| {
        let h_prof = engine.get_value();
        let next = match h_prof.audio_profile.get_untracked() {
            AcousticProfile::Fast => AcousticProfile::Audible,
            AcousticProfile::Audible => AcousticProfile::Ultrasonic,
            AcousticProfile::Ultrasonic => AcousticProfile::Fast,
        };
        h_prof.audio_profile.set(next);
        let label = match next {
            AcousticProfile::Fast => "Fast (1.0-5.2 kHz)",
            AcousticProfile::Audible => {
                "Audible 4x4 MFSK (1.05-3.7 kHz), slower, for loud or echoing rooms"
            }
            AcousticProfile::Ultrasonic => "Ultrasonic 4-FSK (16.1-17.6 kHz)",
        };
        h_prof.push_system(format!(
            "TX audio profile -> {label} (RX always listens for all three)"
        ));
    };

    let trigger_announce = move |_| {
        let h_ann = engine.get_value();
        h_ann.send_announce();
        h_ann.push_system("Broadcast signed Announce beacon on active transports.");
    };

    let connect_ble = move |_| {
        let h_ble = engine.get_value();
        #[cfg(target_arch = "wasm32")]
        {
            let h_data = h_ble.clone();
            let on_data = Closure::wrap(Box::new(move |link: String, arr: js_sys::Uint8Array| {
                h_data.on_rx_bytes(TransportKind::Bluetooth, Some(&link), &arr.to_vec());
            })
                as Box<dyn FnMut(String, js_sys::Uint8Array)>);

            let h_stat = h_ble.clone();
            let on_status = Closure::wrap(Box::new(move |msg: String| {
                h_stat.ble_status.set(msg);
            }) as Box<dyn FnMut(String)>);

            let h_done = h_ble.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let prom = js_bridge::ble_connect(
                    on_data.as_ref().unchecked_ref(),
                    on_status.as_ref().unchecked_ref(),
                );
                on_data.forget();
                on_status.forget();
                if let Ok(ok) = wasm_bindgen_futures::JsFuture::from(prom).await {
                    if ok.as_bool().unwrap_or(false) {
                        h_done
                            .router
                            .lock()
                            .unwrap()
                            .set_transport_available(TransportKind::Bluetooth, true);
                        h_done.send_announce();
                    }
                }
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = h_ble;
    };

    let create_wifi_offer = Callback::new(move |_| {
        let h_offer = engine.get_value();
        #[cfg(target_arch = "wasm32")]
        {
            h_offer
                .pairing_status
                .set("Gathering local hotspot ICE candidates...".into());
            let h_data = h_offer.clone();
            let on_data = Closure::wrap(Box::new(move |link: String, arr: js_sys::Uint8Array| {
                h_data.on_rx_bytes(TransportKind::Wifi, Some(&link), &arr.to_vec());
            })
                as Box<dyn FnMut(String, js_sys::Uint8Array)>);

            let h_stat = h_offer.clone();
            let on_status = Closure::wrap(Box::new(move |msg: String| {
                h_stat.on_rtc_status(&msg);
            }) as Box<dyn FnMut(String)>);

            let h_res = h_offer.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let prom = js_bridge::webrtc_create_offer(
                    on_data.as_ref().unchecked_ref(),
                    on_status.as_ref().unchecked_ref(),
                );
                on_data.forget();
                on_status.forget();
                match wasm_bindgen_futures::JsFuture::from(prom).await {
                    Ok(js_val) => {
                        if let Some(raw) = js_val.as_string() {
                            let tok = encode_signal(&raw);
                            offer_qr_svg.set(render_qr_svg(&tok).unwrap_or_default());
                            offer_token.set(tok);
                            h_res.pairing_status.set(
                                "Offer ready! Share QR, copy code, or chirp over Sound.".into(),
                            );
                        }
                    }
                    Err(e) => h_res.pairing_status.set(format!("Offer error: {e:?}")),
                }
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = h_offer;
    });

    let accept_remote_token = Callback::new(move |_| {
        let h_accept = engine.get_value();
        let raw_tok = h_accept.remote_token_input.get_untracked();
        let Ok(sdp_json) = decode_signal(&raw_tok) else {
            h_accept.pairing_status.set("Invalid pairing token.".into());
            return;
        };
        #[cfg(target_arch = "wasm32")]
        {
            let is_offer = sdp_json.contains("\"offer\"");
            let h_done = h_accept.clone();
            if is_offer {
                h_done
                    .pairing_status
                    .set("Creating WebRTC Answer...".into());
                let h_data = h_done.clone();
                let on_data =
                    Closure::wrap(Box::new(move |link: String, arr: js_sys::Uint8Array| {
                        h_data.on_rx_bytes(TransportKind::Wifi, Some(&link), &arr.to_vec());
                    })
                        as Box<dyn FnMut(String, js_sys::Uint8Array)>);
                let h_stat = h_done.clone();
                let on_status = Closure::wrap(Box::new(move |msg: String| {
                    h_stat.on_rtc_status(&msg);
                }) as Box<dyn FnMut(String)>);
                wasm_bindgen_futures::spawn_local(async move {
                    let prom = js_bridge::webrtc_accept_offer(
                        &sdp_json,
                        on_data.as_ref().unchecked_ref(),
                        on_status.as_ref().unchecked_ref(),
                    );
                    on_data.forget();
                    on_status.forget();
                    match wasm_bindgen_futures::JsFuture::from(prom).await {
                        Ok(js_val) => {
                            if let Some(ans_raw) = js_val.as_string() {
                                let tok = encode_signal(&ans_raw);
                                answer_qr_svg.set(render_qr_svg(&tok).unwrap_or_default());
                                answer_token.set(tok);
                                h_done.pairing_status.set(
                                    "Answer ready! Send this back to the host via QR, text, or Sound.".into(),
                                );
                            }
                        }
                        Err(e) => h_done.pairing_status.set(format!("Answer error: {e:?}")),
                    }
                });
            } else {
                wasm_bindgen_futures::spawn_local(async move {
                    // "Connected" is shown only once the channel really opens (on_rtc_status).
                    h_done
                        .pairing_status
                        .set("Answer accepted, connecting...".into());
                    let prom = js_bridge::webrtc_accept_answer(&sdp_json);
                    if let Err(e) = wasm_bindgen_futures::JsFuture::from(prom).await {
                        h_done
                            .pairing_status
                            .set(format!("Accept answer error: {e:?}"));
                    }
                });
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = sdp_json;
    });

    let connect_ws_relay = Callback::new(move |_| {
        let h_ws = engine.get_value();
        #[cfg(target_arch = "wasm32")]
        h_ws.connect_relay(wifi_ws_url.get_untracked(), false);
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (&h_ws, wifi_ws_url);
    });

    #[cfg(target_arch = "wasm32")]
    {
        let h = handles.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let found = wasm_bindgen_futures::JsFuture::from(js_bridge::own_relay_url()).await;
            if let Some(url) = found.ok().and_then(|v| v.as_string()) {
                if !url.is_empty() {
                    wifi_ws_url.set(url.clone());
                    h.connect_relay(url, true);
                }
            }
        });
    }

    let scan_qr_camera = Callback::new(move |_| {
        let h_qr_scan = engine.get_value();
        #[cfg(target_arch = "wasm32")]
        {
            let h_ok = h_qr_scan.clone();
            let on_res = Closure::wrap(Box::new(move |val: String| {
                h_ok.remote_token_input.set(val);
                h_ok.pairing_status
                    .set("Scanned QR! Click Accept Token.".into());
            }) as Box<dyn FnMut(String)>);
            let h_err = h_qr_scan.clone();
            let on_err = Closure::wrap(Box::new(move |err: String| {
                h_err.pairing_status.set(err);
            }) as Box<dyn FnMut(String)>);
            wasm_bindgen_futures::spawn_local(async move {
                let _ = wasm_bindgen_futures::JsFuture::from(js_bridge::start_qr_scan(
                    "qr-video",
                    on_res.as_ref().unchecked_ref(),
                    on_err.as_ref().unchecked_ref(),
                ))
                .await;
                on_res.forget();
                on_err.forget();
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = h_qr_scan;
    });

    let chirp_offer_cb = Callback::new(move |_| {
        engine.get_value().chirp_token(&offer_token.get_untracked());
    });

    let chirp_answer_cb = Callback::new(move |_| {
        engine
            .get_value()
            .chirp_token(&answer_token.get_untracked());
    });

    let on_wipe_tap = move |_| {
        let count = wipe_taps.get_untracked() + 1;
        if count >= 3 {
            wipe_taps.set(0);
            engine.get_value().execute_wipe();
        } else {
            wipe_taps.set(count);
        }
    };

    let submit_input = Callback::new(move |_| {
        let h_send = engine.get_value();
        let raw = input_text.get_untracked();
        input_text.set(String::new());
        let Some(cmd) = parse_input(&raw) else {
            return;
        };

        let final_cmd = if let (Some(target_pid), IrcCommand::SendText(txt)) =
            (dm_target.get_untracked(), &cmd)
        {
            IrcCommand::Msg {
                target: target_pid.to_hex(),
                text: txt.clone(),
            }
        } else {
            cmd
        };

        let now = now_secs();
        match final_cmd {
            IrcCommand::Nick(new_nick) => {
                {
                    let mut r = h_send.router.lock().unwrap();
                    r.identity.nick = new_nick.clone();
                    save_identity(&r.identity);
                }
                h_send.my_nick.set(new_nick.clone());
                h_send.send_announce();
                h_send.push_system(format!("Nickname changed to {new_nick}"));
            }
            IrcCommand::Who => {
                let list = h_send.peers.get_untracked();
                if list.is_empty() {
                    h_send.push_system("No reachable peers yet.");
                } else {
                    for p in list {
                        h_send.push_system(format!(
                            "  {} (@{}) via [{}] hops={} e2ee={}",
                            p.nick,
                            p.short_id,
                            p.transports.join(","),
                            p.hops,
                            p.e2ee_ready
                        ));
                    }
                }
            }
            IrcCommand::Msg { target, text } => {
                let pid_opt = h_send.router.lock().unwrap().resolve_peer(&target);
                if let Some(pid) = pid_opt {
                    let outcome = h_send.router.lock().unwrap().send_private(now, pid, &text);
                    let id = h_send.next_msg_id.get_untracked();
                    h_send.next_msg_id.set(id + 1);
                    let ch = h_send.active_channel.get_untracked();
                    h_send.messages.update(|list| {
                        list.push(UiMessage {
                            id,
                            time: format_clock(now),
                            sender: format!("-> @{target}"),
                            channel: ch,
                            text: text.clone(),
                            transport_tag: "PM".into(),
                            hops: 0,
                            verified: true,
                            is_pm: true,
                            is_system: false,
                        });
                    });
                    h_send.apply_outcome(outcome);
                } else {
                    h_send.push_system(format!("Unknown peer '{target}'. Run /who to list peers."));
                }
            }
            IrcCommand::Slap(target) => {
                let ch = h_send.active_channel.get_untracked();
                let line = format!("* slaps {target} around a bit with a large trout *");
                let frames = h_send.router.lock().unwrap().send_public(now, &ch, &line);
                let id = h_send.next_msg_id.get_untracked();
                h_send.next_msg_id.set(id + 1);
                let me = format!(
                    "{}@{}",
                    h_send.my_nick.get_untracked(),
                    h_send.my_peer_id.get_untracked()
                );
                h_send.messages.update(|list| {
                    list.push(UiMessage {
                        id,
                        time: format_clock(now),
                        sender: me,
                        channel: ch,
                        text: line,
                        transport_tag: h_send.mode.get_untracked().label().into(),
                        hops: 0,
                        verified: true,
                        is_pm: false,
                        is_system: false,
                    });
                });
                h_send.dispatch_outbound(frames);
            }
            IrcCommand::Mode(new_mode) => h_send.set_mode(new_mode),
            IrcCommand::Join(ch) => {
                h_send.router.lock().unwrap().active_channel = ch.clone();
                h_send.active_channel.set(ch.clone());
                h_send.push_system(format!("Joined channel {ch}"));
            }
            IrcCommand::Clear => h_send.messages.set(Vec::new()),
            IrcCommand::Wipe => h_send.execute_wipe(),
            IrcCommand::Help => {
                for line in HELP_TEXT.lines() {
                    h_send.push_system(line);
                }
            }
            IrcCommand::SendText(text) => {
                let ch = h_send.active_channel.get_untracked();
                let frames = h_send.router.lock().unwrap().send_public(now, &ch, &text);
                let id = h_send.next_msg_id.get_untracked();
                h_send.next_msg_id.set(id + 1);
                let me = format!(
                    "{}@{}",
                    h_send.my_nick.get_untracked(),
                    h_send.my_peer_id.get_untracked()
                );
                h_send.messages.update(|list| {
                    list.push(UiMessage {
                        id,
                        time: format_clock(now),
                        sender: me,
                        channel: ch,
                        text,
                        transport_tag: h_send.mode.get_untracked().label().into(),
                        hops: 0,
                        verified: true,
                        is_pm: false,
                        is_system: false,
                    });
                });
                h_send.dispatch_outbound(frames);
            }
            IrcCommand::Unknown(err) => h_send.push_system(err),
        }
    });

    view! {
        <div class="shell">
            <header class="topbar">
                <div class="brand">
                    <span class="brand-dot"></span>
                    <span>"SAMVADAM"</span>
                    <span class="peer-badge">
                        {move || format!("{}@{}", my_nick.get(), my_peer_id.get())}
                    </span>
                </div>

                <div class="mode-switcher">
                    <button
                        class=move || if mode.get() == TransportMode::Auto { "mode-btn active" } else { "mode-btn" }
                        on:click=move |_| engine.get_value().set_mode(TransportMode::Auto)
                    >"Auto"</button>
                    <button
                        class=move || if mode.get() == TransportMode::SoundOnly { "mode-btn active" } else { "mode-btn" }
                        on:click=move |_| engine.get_value().set_mode(TransportMode::SoundOnly)
                    >"Sound"</button>
                    <button
                        class=move || if mode.get() == TransportMode::WifiOnly { "mode-btn active" } else { "mode-btn" }
                        on:click=move |_| engine.get_value().set_mode(TransportMode::WifiOnly)
                    >"Wi-Fi"</button>
                    <button
                        class=move || if mode.get() == TransportMode::BluetoothOnly { "mode-btn active" } else { "mode-btn" }
                        on:click=move |_| engine.get_value().set_mode(TransportMode::BluetoothOnly)
                    >"Bluetooth"</button>
                </div>

                <button class="wipe-btn" on:click=on_wipe_tap>
                    {move || {
                        let t = wipe_taps.get();
                        if t == 0 { "Panic Wipe (3x)".into() } else { format!("Confirm Wipe ({t}/3)") }
                    }}
                </button>
            </header>

            <div class="main-grid">
                <aside class="sidebar">
                    <div>
                        <h3 class="panel-title">"Channels"</h3>
                        <div
                            class=move || if active_channel.get() == "#mesh" && dm_target.get().is_none() { "list-item active" } else { "list-item" }
                            on:click=move |_| { dm_target.set(None); active_channel.set("#mesh".into()); }
                        >
                            <span>"#mesh"</span>
                            <span class="tag">"all"</span>
                        </div>
                        <div
                            class=move || if active_channel.get() == "#local" && dm_target.get().is_none() { "list-item active" } else { "list-item" }
                            on:click=move |_| { dm_target.set(None); active_channel.set("#local".into()); }
                        >
                            <span>"#local"</span>
                            <span class="tag">"room"</span>
                        </div>
                    </div>

                    <div>
                        <h3 class="panel-title">{move || format!("Peers ({})", peers.get().len())}</h3>
                        <For
                            each=move || peers.get()
                            key=|p| (p.hex_id.clone(), p.nick.clone(), p.transports.clone())
                            children=move |peer| {
                                let pid = peer.peer_id;
                                view! {
                                    <div
                                        class=move || if dm_target.get() == Some(pid) { "list-item active" } else { "list-item" }
                                        on:click=move |_| {
                                            if dm_target.get_untracked() == Some(pid) {
                                                dm_target.set(None);
                                            } else {
                                                dm_target.set(Some(pid));
                                            }
                                        }
                                    >
                                        <span>{format!("{}@{}", peer.nick, peer.short_id)}</span>
                                        <span class="tag">{peer.transports.join("/")}</span>
                                    </div>
                                }
                            }
                        />
                    </div>
                </aside>

                <main class="chat-col">
                    <div class="transport-dock">
                        <div class="dock-group">
                            <button class="btn" on:click=toggle_mic>
                                {move || if mic_listening.get() { "Stop Mic" } else { "Listen Mic" }}
                            </button>
                            <button class="btn" on:click=toggle_audio_profile>
                                {move || match audio_profile.get() {
                                    AcousticProfile::Fast => "TX: Fast",
                                    AcousticProfile::Audible => "TX: Audible",
                                    AcousticProfile::Ultrasonic => "TX: Ultrasonic",
                                }}
                            </button>
                            <div class="meter">
                                <div class="meter-fill" style=move || format!("width: {}%", (audio_level.get() * 100.0) as u32)></div>
                            </div>
                            <span class="sound-stat">{move || sound_status.get()}</span>
                        </div>

                        <div class="dock-group">
                            <button class="btn" on:click=move |_| show_wifi_modal.set(true)>
                                {move || format!("Wi-Fi Hotspot ({})", wifi_peers_count.get())}
                            </button>
                            <button class="btn" on:click=connect_ble>
                                {move || if ble_supported.get() { "Pair BLE" } else { "BLE (Chromium)" }}
                            </button>
                            <button class="btn primary" on:click=trigger_announce>
                                "Announce"
                            </button>
                        </div>
                    </div>

                    <div class="messages">
                        <For
                            each=move || {
                                let ch = active_channel.get();
                                messages
                                    .get()
                                    .into_iter()
                                    .filter(move |m| m.is_system || m.is_pm || m.channel == ch)
                            }
                            key=|m| m.id
                            children=move |m| {
                                let cls = if m.is_system {
                                    "msg-row system"
                                } else if m.is_pm {
                                    "msg-row pm"
                                } else {
                                    "msg-row"
                                };
                                view! {
                                    <div class=cls>
                                        <span class="msg-time">{m.time}</span>
                                        <span class="msg-nick">{m.sender}</span>
                                        <span>{m.text}</span>
                                        <span class="msg-meta">
                                            {if m.is_system {
                                                String::new()
                                            } else {
                                                format!("[{} · {}h]", m.transport_tag, m.hops)
                                            }}
                                        </span>
                                    </div>
                                }
                            }
                        />
                    </div>

                    <div class="composer">
                        <input
                            type="text"
                            placeholder=move || {
                                if let Some(pid) = dm_target.get() {
                                    format!("Encrypted PM to @{} (or /help)...", pid.short_hex())
                                } else {
                                    format!("Message {} or /nick, /mode, /msg, /slap...", active_channel.get())
                                }
                            }
                            prop:value=move || input_text.get()
                            on:input=move |ev| input_text.set(event_target_value(&ev))
                            on:keydown=move |ev| {
                                if ev.key() == "Enter" {
                                    submit_input.run(());
                                }
                            }
                        />
                        <button class="btn primary" on:click=move |_| submit_input.run(())>"Send"</button>
                    </div>
                </main>
            </div>

            <Show when=move || show_wifi_modal.get()>
                <div class="modal-backdrop">
                    <div class="modal">
                        <div style="display:flex;justify-content:space-between;align-items:center;">
                            <strong style="font-family:var(--mono);">"Wi-Fi Hotspot Pairing (Offline LAN)"</strong>
                            <button class="btn" on:click=move |_| show_wifi_modal.set(false)>"Close"</button>
                        </div>
                        <p style="margin:0;color:var(--muted);font-size:12px;">
                            {move || pairing_status.get()}
                        </p>

                        <div class="dock-group">
                            <button class="btn primary" on:click=move |_| create_wifi_offer.run(())>"1. Create Host Offer"</button>
                            <button class="btn" on:click=move |_| chirp_offer_cb.run(())>"Chirp Offer via Sound"</button>
                            <button class="btn" on:click=move |_| scan_qr_camera.run(())>"Scan Peer QR"</button>
                        </div>

                        <Show when=move || !offer_token.get().is_empty()>
                            <div class="qr-box" inner_html=move || offer_qr_svg.get()></div>
                            <textarea readonly prop:value=move || offer_token.get()></textarea>
                        </Show>

                        <video id="qr-video" style="width:100%;max-height:180px;border-radius:8px;display:block;background:#000;"></video>

                        <label style="font-family:var(--mono);font-size:12px;">"Paste / Scanned Peer Offer or Answer Token:"</label>
                        <textarea
                            placeholder="Paste SVW1:... token here (or decode via Sound / QR)"
                            prop:value=move || remote_token_input.get()
                            on:input=move |ev| remote_token_input.set(event_target_value(&ev))
                        ></textarea>
                        <button class="btn primary" on:click=move |_| accept_remote_token.run(())>"2. Accept Token"</button>

                        <Show when=move || !answer_token.get().is_empty()>
                            <div class="dock-group">
                                <span style="font-family:var(--mono);font-size:12px;">"Send Answer back to Host:"</span>
                                <button class="btn" on:click=move |_| chirp_answer_cb.run(())>"Chirp Answer via Sound"</button>
                            </div>
                            <div class="qr-box" inner_html=move || answer_qr_svg.get()></div>
                            <textarea readonly prop:value=move || answer_token.get()></textarea>
                        </Show>

                        <hr style="border-color:var(--border);width:100%;" />
                        <div style="font-family:var(--mono);font-size:12px;">
                            "Optional samvadam-node WebSocket Relay (" {move || wifi_ws_status.get()} ")"
                        </div>
                        <div class="dock-group">
                            <input
                                style="flex:1;background:var(--bg);border:1px solid var(--border);color:var(--text);padding:6px;border-radius:6px;font-family:var(--mono);"
                                prop:value=move || wifi_ws_url.get()
                                on:input=move |ev| wifi_ws_url.set(event_target_value(&ev))
                            />
                            <button class="btn" on:click=move |_| connect_ws_relay.run(())>"Connect WS"</button>
                        </div>
                        <div style="font-family:var(--mono);font-size:11px;color:var(--muted);">
                            "BLE status: " {move || ble_status.get()}
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}
