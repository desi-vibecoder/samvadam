#[cfg(target_arch = "wasm32")]
mod wasm {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(inline_js = r#"
    const SAMVADAM_BLE_SERVICE = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0001";
    const SAMVADAM_BLE_TX_CHAR = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0002";
    const SAMVADAM_BLE_RX_CHAR = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0003";

    const state = {
      audioCtx: null,
      micStream: null,
      micSource: null,
      processor: null,
      txUntilMs: 0,
      rtcPeers: new Map(), // id -> { pc, dc }
      pendingPc: null,
      pendingId: null,
      bleDevices: [], // { device, txChar }
      qrStream: null,
    };

    function ensureAudioCtx() {
      if (!state.audioCtx) {
        const Ctx = window.AudioContext || window.webkitAudioContext;
        try {
          state.audioCtx = new Ctx({ sampleRate: 48000 });
        } catch (_) {
          state.audioCtx = new Ctx();
        }
      }
      if (state.audioCtx.state === "suspended") {
        state.audioCtx.resume().catch(() => {});
      }
      return state.audioCtx;
    }

    export function audio_sample_rate() {
      const ctx = ensureAudioCtx();
      return ctx.sampleRate || 48000;
    }

    export async function start_audio_input(onSamples, onStatus) {
      try {
        const ctx = ensureAudioCtx();
        if (state.micStream) {
          onStatus("Listening @ " + ctx.sampleRate + " Hz (AUD+ULT)");
          return true;
        }
        if (!window.isSecureContext) {
          onStatus("Browsers allow the microphone only on the https site. Wi-Fi chat works here.");
          return false;
        }
        const stream = await navigator.mediaDevices.getUserMedia({
          audio: {
            echoCancellation: false,
            noiseSuppression: false,
            autoGainControl: false,
          }
        });
        state.micStream = stream;
        state.micSource = ctx.createMediaStreamSource(stream);
        const proc = ctx.createScriptProcessor(1024, 1, 1);
        proc.onaudioprocess = (ev) => {
          if (performance.now() < state.txUntilMs) return;
          const ch = ev.inputBuffer.getChannelData(0);
          onSamples(ch);
        };
        const muteGain = ctx.createGain();
        muteGain.gain.value = 0;
        state.micSource.connect(proc);
        proc.connect(muteGain);
        muteGain.connect(ctx.destination);
        state.processor = proc;
        onStatus("Listening @ " + ctx.sampleRate + " Hz (AUD+ULT)");
        return true;
      } catch (e) {
        onStatus("Mic error: " + (e && e.message ? e.message : String(e)));
        return false;
      }
    }

    export function stop_audio_input() {
      if (state.processor) {
        try { state.processor.disconnect(); } catch (_) {}
        state.processor = null;
      }
      if (state.micSource) {
        try { state.micSource.disconnect(); } catch (_) {}
        state.micSource = null;
      }
      if (state.micStream) {
        state.micStream.getTracks().forEach((t) => t.stop());
        state.micStream = null;
      }
    }

    export function play_audio_pcm(samples, sampleRate) {
      const ctx = ensureAudioCtx();
      const sr = sampleRate || ctx.sampleRate || 48000;
      const buf = ctx.createBuffer(1, samples.length, sr);
      buf.copyToChannel(samples, 0);
      const src = ctx.createBufferSource();
      src.buffer = buf;
      src.connect(ctx.destination);
      const durationMs = (samples.length / sr) * 1000;
      const latencyMs = Math.min(500, ((ctx.outputLatency || 0) + (ctx.baseLatency || 0)) * 1000);
      state.txUntilMs = performance.now() + durationMs + Math.max(220, latencyMs + 150);
      src.start();
    }

    function waitIceComplete(pc, timeoutMs = 1500) {
      return new Promise((resolve) => {
        if (pc.iceGatheringState === "complete") {
          resolve();
          return;
        }
        const timer = setTimeout(() => {
          pc.removeEventListener("icegatheringstatechange", onChange);
          resolve();
        }, timeoutMs);
        function onChange() {
          if (pc.iceGatheringState === "complete") {
            clearTimeout(timer);
            pc.removeEventListener("icegatheringstatechange", onChange);
            resolve();
          }
        }
        pc.addEventListener("icegatheringstatechange", onChange);
      });
    }

    function watchConnection(pc, onStatus) {
      pc.addEventListener("connectionstatechange", () => {
        if (pc.connectionState === "failed") onStatus("failed");
      });
    }

    // An https page may not open ws:// connections, except to this same computer.
    // The relay address, when this page was opened from a samvadam-node. Otherwise "".
    export async function own_relay_url() {
      if (location.protocol !== "http:") return "";
      try {
        const resp = await fetch("/relay", { cache: "no-store" });
        const ours = resp.ok && (await resp.text()) === "samvadam-node";
        return ours ? "ws://" + location.host + "/ws" : "";
      } catch (_) {
        return "";
      }
    }

    // Opens the web app served by the node itself. Returns its address.
    export function open_node_page(wsUrl) {
      const page = "http://" + new URL(wsUrl).host + "/";
      window.open(page, "_blank", "noopener");
      return page;
    }

    export function ws_blocked_by_https(url) {
      try {
        const u = new URL(url);
        const local = ["localhost", "127.0.0.1", "[::1]"].includes(u.hostname);
        return location.protocol === "https:" && u.protocol === "ws:" && !local;
      } catch (_) {
        return false;
      }
    }

    function wireDataChannel(peerId, pc, dc, onData, onStatus) {
      dc.binaryType = "arraybuffer";
      dc.onopen = () => {
        state.rtcPeers.set(peerId, { pc, dc });
        onStatus("open:" + state.rtcPeers.size);
      };
      dc.onclose = () => {
        state.rtcPeers.delete(peerId);
        onStatus("open:" + state.rtcPeers.size);
      };
      dc.onmessage = (ev) => {
        if (ev.data instanceof ArrayBuffer) {
          onData(peerId, new Uint8Array(ev.data));
        }
      };
    }

    export async function webrtc_create_offer(onData, onStatus) {
      const peerId = "rtc-" + Math.random().toString(36).slice(2, 10);
      const pc = new RTCPeerConnection({ iceServers: [] });
      watchConnection(pc, onStatus);
      const dc = pc.createDataChannel("samvadam", { ordered: true });
      wireDataChannel(peerId, pc, dc, onData, onStatus);
      state.pendingPc = pc;
      state.pendingId = peerId;
      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      await waitIceComplete(pc);
      return JSON.stringify(pc.localDescription);
    }

    export async function webrtc_accept_offer(offerJson, onData, onStatus) {
      const peerId = "rtc-" + Math.random().toString(36).slice(2, 10);
      const pc = new RTCPeerConnection({ iceServers: [] });
      watchConnection(pc, onStatus);
      pc.ondatachannel = (ev) => {
        wireDataChannel(peerId, pc, ev.channel, onData, onStatus);
      };
      const desc = JSON.parse(offerJson);
      await pc.setRemoteDescription(desc);
      const answer = await pc.createAnswer();
      await pc.setLocalDescription(answer);
      await waitIceComplete(pc);
      return JSON.stringify(pc.localDescription);
    }

    export async function webrtc_accept_answer(answerJson) {
      if (!state.pendingPc) {
        throw new Error("No pending WebRTC offer waiting for an answer");
      }
      const desc = JSON.parse(answerJson);
      await state.pendingPc.setRemoteDescription(desc);
      state.pendingPc = null;
      state.pendingId = null;
    }

    export function webrtc_broadcast(bytes) {
      let sent = 0;
      for (const { dc } of state.rtcPeers.values()) {
        if (dc && dc.readyState === "open") {
          dc.send(bytes);
          sent++;
        }
      }
      return sent;
    }

    export function webrtc_peer_count() {
      let count = 0;
      for (const { dc } of state.rtcPeers.values()) {
        if (dc && dc.readyState === "open") count++;
      }
      return count;
    }

    export function ble_is_supported() {
      return typeof navigator !== "undefined" && !!navigator.bluetooth;
    }

    export async function ble_connect(onData, onStatus) {
      if (!window.isSecureContext) {
        onStatus("Browsers allow Bluetooth only on the https site.");
        return false;
      }
      if (!navigator.bluetooth) {
        onStatus("Web Bluetooth unsupported in this browser (use Chromium on Android/Desktop).");
        return false;
      }
      try {
        onStatus("Scanning for Samvadam BLE mesh peers...");
        const device = await navigator.bluetooth.requestDevice({
          filters: [{ services: [SAMVADAM_BLE_SERVICE] }],
        });
        const server = await device.gatt.connect();
        const service = await server.getPrimaryService(SAMVADAM_BLE_SERVICE);
        const txChar = await service.getCharacteristic(SAMVADAM_BLE_TX_CHAR);
        const rxChar = await service.getCharacteristic(SAMVADAM_BLE_RX_CHAR);
        const linkId = "ble-" + (device.id || Math.random().toString(36).slice(2, 8));
        rxChar.addEventListener("characteristicvaluechanged", (ev) => {
          const val = ev.target.value;
          if (val) {
            onData(linkId, new Uint8Array(val.buffer, val.byteOffset, val.byteLength));
          }
        });
        // Last, because the other side says hello as soon as this succeeds.
        await rxChar.startNotifications();
        device.addEventListener("gattserverdisconnected", () => {
          state.bleDevices = state.bleDevices.filter((d) => d.linkId !== linkId);
          onStatus("BLE peers: " + state.bleDevices.length);
        });
        state.bleDevices.push({ linkId, device, txChar });
        onStatus("BLE connected: " + (device.name || linkId) + " (total " + state.bleDevices.length + ")");
        return true;
      } catch (e) {
        onStatus("BLE: " + (e && e.message ? e.message : String(e)));
        return false;
      }
    }

    // A device refuses a second write while one is still running, so writes take turns.
    export function ble_broadcast(bytes) {
      state.bleTurn = (state.bleTurn || Promise.resolve()).then(() => ble_write_all(bytes));
      return state.bleTurn;
    }

    async function ble_write_all(bytes) {
      for (const entry of state.bleDevices) {
        try {
          if (entry.txChar.properties && entry.txChar.properties.writeWithoutResponse) {
            await entry.txChar.writeValueWithoutResponse(bytes);
          } else {
            await entry.txChar.writeValue(bytes);
          }
        } catch (_) {}
      }
    }

    export async function start_qr_scan(videoElId, onResult, onError) {
      try {
        if (!("BarcodeDetector" in window)) {
          onError("Camera QR auto-scan requires BarcodeDetector (Chrome/Edge/Android). Paste code below.");
          return;
        }
        const detector = new BarcodeDetector({ formats: ["qr_code"] });
        const stream = await navigator.mediaDevices.getUserMedia({
          video: { facingMode: "environment" }
        });
        state.qrStream = stream;
        const video = document.getElementById(videoElId);
        if (!video) return;
        video.srcObject = stream;
        await video.play();
        const tick = async () => {
          if (!state.qrStream) return;
          try {
            const codes = await detector.detect(video);
            if (codes && codes.length > 0 && codes[0].rawValue) {
              stop_qr_scan();
              onResult(codes[0].rawValue);
              return;
            }
          } catch (_) {}
          requestAnimationFrame(tick);
        };
        requestAnimationFrame(tick);
      } catch (e) {
        onError("Camera error: " + (e && e.message ? e.message : String(e)));
      }
    }

    export function stop_qr_scan() {
      if (state.qrStream) {
        state.qrStream.getTracks().forEach((t) => t.stop());
        state.qrStream = null;
      }
    }
    "#)]
    extern "C" {
        pub fn audio_sample_rate() -> f32;
        pub fn start_audio_input(
            on_samples: &js_sys::Function,
            on_status: &js_sys::Function,
        ) -> js_sys::Promise;
        pub fn stop_audio_input();
        pub fn play_audio_pcm(samples: &[f32], sample_rate: f32);

        pub fn ws_blocked_by_https(url: &str) -> bool;
        pub fn own_relay_url() -> js_sys::Promise;
        pub fn open_node_page(ws_url: &str) -> String;

        pub fn webrtc_create_offer(
            on_data: &js_sys::Function,
            on_status: &js_sys::Function,
        ) -> js_sys::Promise;
        pub fn webrtc_accept_offer(
            offer_json: &str,
            on_data: &js_sys::Function,
            on_status: &js_sys::Function,
        ) -> js_sys::Promise;
        pub fn webrtc_accept_answer(answer_json: &str) -> js_sys::Promise;
        pub fn webrtc_broadcast(bytes: &[u8]) -> u32;
        pub fn webrtc_peer_count() -> u32;

        pub fn ble_is_supported() -> bool;
        pub fn ble_connect(
            on_data: &js_sys::Function,
            on_status: &js_sys::Function,
        ) -> js_sys::Promise;
        pub fn ble_broadcast(bytes: &[u8]) -> js_sys::Promise;

        pub fn start_qr_scan(
            video_el_id: &str,
            on_result: &js_sys::Function,
            on_error: &js_sys::Function,
        ) -> js_sys::Promise;
        pub fn stop_qr_scan();
    }
}

#[cfg(target_arch = "wasm32")]
pub use wasm::*;
