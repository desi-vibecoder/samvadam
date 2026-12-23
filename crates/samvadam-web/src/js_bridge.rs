#[cfg(target_arch = "wasm32")]
mod wasm {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(inline_js = r#"
    const SAMVADAM_BLE_SERVICE = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0001";
    const SAMVADAM_BLE_TX_CHAR = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0002";
    const SAMVADAM_BLE_RX_CHAR = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0003";

    const state = {
      audioCtx: null,
      audioCtxWatched: false,
      audioSessionWatched: false,
      micStream: null,
      micSource: null,
      processor: null,
      muteGain: null,
      micWanted: false,
      micOpening: false,
      onSamples: null,
      onStatus: null,
      onMicState: null,
      txStartTimer: null,
      txUntilMs: 0,
      logger: null,
      rtcPeers: new Map(), // id -> { pc, dc }
      pendingPc: null,
      pendingId: null,
      bleDevices: [], // { device, txChar }
      qrStream: null,
    };

    function errText(e) {
      if (!e) return "unknown error";
      if (e.name && e.message) return e.name + ": " + e.message;
      return e.message ? e.message : String(e);
    }

    function vlog(tag, msg) {
      try {
        console.log("[samvadam][" + tag + "] " + msg);
      } catch (_) {}
      if (state.logger) {
        try { state.logger(tag, msg); } catch (_) {}
      }
    }

    export function set_debug_logger(cb) {
      state.logger = cb;
    }

    function isIOS() {
      if (typeof navigator === "undefined") return false;
      const ua = navigator.userAgent || "";
      return /iPad|iPhone|iPod/.test(ua) ||
        (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);
    }

    function sessionInfo() {
      if (typeof navigator === "undefined" || !("audioSession" in navigator)) {
        return "none";
      }
      try {
        return navigator.audioSession.type + "/" + navigator.audioSession.state;
      } catch (e) {
        return "err:" + errText(e);
      }
    }

    function setAudioSessionType(type) {
      if (typeof navigator === "undefined" || !("audioSession" in navigator)) {
        return null;
      }
      try {
        const prev = navigator.audioSession.type;
        if (prev !== type) {
          navigator.audioSession.type = type;
          vlog("AUDIO", "audioSession.type: " + prev + " -> " + navigator.audioSession.type + " (state=" + navigator.audioSession.state + ")");
        }
        return navigator.audioSession.type;
      } catch (e) {
        vlog("ERR", "audioSession.type=" + type + " failed: " + errText(e));
        return null;
      }
    }

    export function env_summary() {
      const ua = typeof navigator !== "undefined" ? (navigator.userAgent || "") : "";
      const ctxInfo = state.audioCtx
        ? state.audioCtx.state + "@" + state.audioCtx.sampleRate + "Hz"
        : "uninitialized";
      return "ios=" + isIOS() +
        " secure=" + !!window.isSecureContext +
        " audioSession=" + sessionInfo() +
        " ctx=" + ctxInfo +
        " ua=" + ua.slice(0, 120);
    }

    export async function copy_text(text) {
      try {
        if (navigator.clipboard && navigator.clipboard.writeText) {
          await navigator.clipboard.writeText(text);
          return true;
        }
      } catch (_) {}
      try {
        const ta = document.createElement("textarea");
        ta.value = text;
        ta.setAttribute("readonly", "");
        ta.style.position = "fixed";
        ta.style.left = "-9999px";
        document.body.appendChild(ta);
        ta.select();
        const ok = document.execCommand("copy");
        document.body.removeChild(ta);
        return !!ok;
      } catch (_) {
        return false;
      }
    }

    function ensureAudioCtx() {
      if (!state.audioCtx) {
        const Ctx = window.AudioContext || window.webkitAudioContext;
        try {
          state.audioCtx = new Ctx({ sampleRate: 48000 });
        } catch (e) {
          vlog("AUDIO", "AudioContext(48k) rejected (" + errText(e) + "), using default rate");
          state.audioCtx = new Ctx();
        }
        const ctx = state.audioCtx;
        vlog("AUDIO", "AudioContext created: state=" + ctx.state + " sr=" + ctx.sampleRate +
          " baseLat=" + (ctx.baseLatency || 0).toFixed(3) +
          " outLat=" + (ctx.outputLatency || 0).toFixed(3) +
          " session=" + sessionInfo());
      }
      const ctx = state.audioCtx;
      if (!state.audioCtxWatched) {
        state.audioCtxWatched = true;
        ctx.addEventListener("statechange", () => {
          vlog("AUDIO", "AudioContext state -> " + ctx.state + " (" + ctx.sampleRate + "Hz, session=" + sessionInfo() + ")");
        });
      }
      if (!state.audioSessionWatched && typeof navigator !== "undefined" && "audioSession" in navigator) {
        state.audioSessionWatched = true;
        try {
          navigator.audioSession.addEventListener("statechange", () => {
            vlog("AUDIO", "audioSession statechange -> " + sessionInfo());
          });
        } catch (_) {}
      }
      if (ctx.state !== "running") {
        const prev = ctx.state;
        ctx.resume().then(() => {
          vlog("AUDIO", "AudioContext.resume(): " + prev + " -> " + ctx.state);
        }).catch((e) => {
          vlog("ERR", "AudioContext.resume() failed: " + errText(e));
        });
      }
      return ctx;
    }

    export function audio_sample_rate() {
      const ctx = ensureAudioCtx();
      return ctx.sampleRate || 48000;
    }

    function releaseMicNodes(keepWanted) {
      if (state.processor) {
        try {
          state.processor.onaudioprocess = null;
          state.processor.disconnect();
        } catch (_) {}
        state.processor = null;
      }
      if (state.micSource) {
        try { state.micSource.disconnect(); } catch (_) {}
        state.micSource = null;
      }
      if (state.muteGain) {
        try { state.muteGain.disconnect(); } catch (_) {}
        state.muteGain = null;
      }
      if (state.micStream) {
        state.micStream.getTracks().forEach((t) => {
          try {
            t.onended = null;
            t.stop();
          } catch (_) {}
        });
        state.micStream = null;
      }
      if (!keepWanted) {
        state.micWanted = false;
        state.micOpening = false;
        if (isIOS()) {
          // Flip playback -> auto so iOS releases play-and-record ("In a Call") immediately.
          setAudioSessionType("playback");
          setAudioSessionType("auto");
        }
      }
    }

    async function openMicStream() {
      if (state.micStream) {
        return true;
      }
      if (state.micOpening) {
        return false;
      }
      if (!window.isSecureContext) {
        const msg = "Browsers allow the microphone only on the https site. Wi-Fi chat works here.";
        if (state.onStatus) state.onStatus(msg);
        vlog("ERR", msg);
        return false;
      }
      state.micOpening = true;
      try {
        // Ensure iOS is not pinned to "playback" before requesting the mic.
        if (isIOS()) {
          setAudioSessionType("auto");
        }
        ensureAudioCtx();
        vlog("AUDIO", "getUserMedia() requesting raw mic (session=" + sessionInfo() + ")");
        const stream = await navigator.mediaDevices.getUserMedia({
          audio: {
            echoCancellation: false,
            noiseSuppression: false,
            autoGainControl: false,
          }
        });
        if (!state.micWanted || audio_is_tx_active()) {
          stream.getTracks().forEach((t) => { try { t.stop(); } catch (_) {} });
          vlog("AUDIO", "mic opened while stopped or transmitting; released immediately");
          return false;
        }
        const ctx = ensureAudioCtx();
        state.micStream = stream;
        const tracks = stream.getAudioTracks();
        if (tracks.length > 0) {
          const track = tracks[0];
          const s = track.getSettings ? track.getSettings() : {};
          vlog("AUDIO", "mic ready: label='" + (track.label || "?") + "' state=" + track.readyState +
            " sr=" + s.sampleRate + " ch=" + s.channelCount +
            " ec=" + s.echoCancellation + " ns=" + s.noiseSuppression + " agc=" + s.autoGainControl +
            " ctx=" + ctx.state + "@" + ctx.sampleRate + "Hz session=" + sessionInfo());
          track.onended = () => {
            vlog("AUDIO", "mic track ended unexpectedly (session=" + sessionInfo() + ")");
            if (state.micStream === stream) {
              releaseMicNodes(false);
              if (state.onStatus) state.onStatus("Mic ended by OS — tap Listen Mic");
              if (state.onMicState) state.onMicState(false);
            }
          };
        }
        state.micSource = ctx.createMediaStreamSource(stream);
        const proc = ctx.createScriptProcessor(1024, 1, 1);
        proc.onaudioprocess = (ev) => {
          if (state.txStartTimer || performance.now() < state.txUntilMs) return;
          const ch = ev.inputBuffer.getChannelData(0);
          if (state.onSamples) state.onSamples(ch);
        };
        const muteGain = ctx.createGain();
        muteGain.gain.value = 0;
        state.micSource.connect(proc);
        proc.connect(muteGain);
        muteGain.connect(ctx.destination);
        state.processor = proc;
        state.muteGain = muteGain;
        const msg = "Listening @ " + ctx.sampleRate + " Hz (FAST+AUD+ULT)";
        if (state.onStatus) state.onStatus(msg);
        return true;
      } catch (e) {
        const msg = "Mic error: " + errText(e);
        vlog("ERR", msg);
        if (state.onStatus) state.onStatus(msg);
        state.micWanted = false;
        if (state.onMicState) state.onMicState(false);
        return false;
      } finally {
        state.micOpening = false;
      }
    }

    export async function start_audio_input(onSamples, onStatus, onMicState) {
      state.onSamples = onSamples;
      state.onStatus = onStatus;
      state.onMicState = onMicState;
      state.micWanted = true;
      if (state.micStream) {
        const ctx = ensureAudioCtx();
        onStatus("Listening @ " + ctx.sampleRate + " Hz (FAST+AUD+ULT)");
        return true;
      }
      return await openMicStream();
    }

    export function stop_audio_input() {
      vlog("AUDIO", "stop_audio_input (ios=" + isIOS() + ")");
      releaseMicNodes(false);
    }

    export function audio_is_tx_active() {
      return !!state.txStartTimer || performance.now() < state.txUntilMs;
    }

    export function resume_mic_if_paused() {
      if (state.micWanted && !state.micStream && !state.micOpening && !audio_is_tx_active()) {
        vlog("AUDIO", "reopening mic after TX burst");
        openMicStream();
      }
    }

    export function play_audio_pcm(samples, sampleRate) {
      // Copy immediately because wasm-bindgen slice views become invalid after this call returns.
      const copy = new Float32Array(samples);
      const ctx = ensureAudioCtx();
      const sr = sampleRate || ctx.sampleRate || 48000;
      const durationMs = (copy.length / sr) * 1000;
      const latencyMs = Math.min(500, ((ctx.outputLatency || 0) + (ctx.baseLatency || 0)) * 1000);
      const tailMs = Math.max(220, latencyMs + 150);
      // On iOS Safari, keeping getUserMedia open while playing routes AudioContext to the earpiece
      // and shows "In a Call" in Control Center. Release the mic for TX and switch to playback.
      const flipForSpeaker = isIOS() && !!state.micStream;
      const switchDelayMs = flipForSpeaker ? 350 : 0;
      const totalMs = switchDelayMs + durationMs + tailMs;
      state.txUntilMs = performance.now() + totalMs;

      const startBuffer = () => {
        state.txStartTimer = null;
        try {
          const activeCtx = ensureAudioCtx();
          const buf = activeCtx.createBuffer(1, copy.length, sr);
          buf.copyToChannel(copy, 0);
          const src = activeCtx.createBufferSource();
          src.buffer = buf;
          src.connect(activeCtx.destination);
          src.onended = () => {
            vlog("AUDIO", "TX playback ended (ctx=" + activeCtx.state + " session=" + sessionInfo() + ")");
          };
          src.start();
          vlog("AUDIO", "TX started: " + copy.length + " samples (" + (durationMs / 1000).toFixed(2) +
            "s @ " + sr + "Hz) ctx=" + activeCtx.state + " session=" + sessionInfo() +
            " iosFlip=" + flipForSpeaker + " tail=" + Math.round(tailMs) + "ms");
        } catch (e) {
          vlog("ERR", "TX playback error: " + errText(e));
        }
      };

      if (flipForSpeaker) {
        releaseMicNodes(true);
        setAudioSessionType("playback");
        vlog("AUDIO", "iOS TX: released mic, switched to playback, waiting " + switchDelayMs + "ms for speaker route");
        if (state.txStartTimer) clearTimeout(state.txStartTimer);
        state.txStartTimer = setTimeout(startBuffer, switchDelayMs);
      } else {
        if (isIOS()) {
          setAudioSessionType("playback");
        }
        startBuffer();
      }
      return totalMs;
    }

    function waitIceComplete(pc, timeoutMs = 1500) {
      return new Promise((resolve) => {
        if (pc.iceGatheringState === "complete") {
          resolve();
          return;
        }
        const timer = setTimeout(() => {
          pc.removeEventListener("icegatheringstatechange", onChange);
          vlog("WIFI", "ICE gathering timed out after " + timeoutMs + "ms (state=" + pc.iceGatheringState + ")");
          resolve();
        }, timeoutMs);
        function onChange() {
          if (pc.iceGatheringState === "complete") {
            clearTimeout(timer);
            pc.removeEventListener("icegatheringstatechange", onChange);
            vlog("WIFI", "ICE gathering complete");
            resolve();
          }
        }
        pc.addEventListener("icegatheringstatechange", onChange);
      });
    }

    function watchConnection(pc, onStatus) {
      pc.addEventListener("connectionstatechange", () => {
        vlog("WIFI", "WebRTC connectionState -> " + pc.connectionState);
        if (pc.connectionState === "failed") onStatus("failed");
      });
      pc.addEventListener("iceconnectionstatechange", () => {
        vlog("WIFI", "WebRTC iceConnectionState -> " + pc.iceConnectionState);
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
        vlog("WIFI", "DataChannel open: " + peerId + " (total=" + state.rtcPeers.size + ")");
        onStatus("open:" + state.rtcPeers.size);
      };
      dc.onclose = () => {
        state.rtcPeers.delete(peerId);
        vlog("WIFI", "DataChannel closed: " + peerId + " (total=" + state.rtcPeers.size + ")");
        onStatus("open:" + state.rtcPeers.size);
      };
      dc.onerror = (ev) => {
        vlog("ERR", "DataChannel error (" + peerId + "): " + (ev && ev.message ? ev.message : "unknown"));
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
        vlog("BLE", "requestDevice() for " + SAMVADAM_BLE_SERVICE);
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
          vlog("BLE", "disconnected: " + linkId + " (left=" + state.bleDevices.length + ")");
          onStatus("BLE peers: " + state.bleDevices.length);
        });
        state.bleDevices.push({ linkId, device, txChar });
        vlog("BLE", "connected: " + (device.name || linkId) + " wnr=" + !!(txChar.properties && txChar.properties.writeWithoutResponse));
        onStatus("BLE connected: " + (device.name || linkId) + " (total " + state.bleDevices.length + ")");
        return true;
      } catch (e) {
        vlog("ERR", "BLE connect failed: " + errText(e));
        onStatus("BLE: " + errText(e));
        return false;
      }
    }

    // A device refuses a second write while one is still running, so writes take turns.
    export function ble_broadcast(bytes) {
      const copy = bytes.slice();
      state.bleTurn = (state.bleTurn || Promise.resolve()).then(() => ble_write_all(copy));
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
          vlog("BLE", "TX " + bytes.length + "B -> " + entry.linkId);
        } catch (e) {
          vlog("ERR", "BLE write failed (" + entry.linkId + ", " + bytes.length + "B): " + errText(e));
        }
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
        onError("Camera error: " + errText(e));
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
        pub fn set_debug_logger(cb: &js_sys::Function);
        pub fn env_summary() -> String;
        pub fn copy_text(text: &str) -> js_sys::Promise;

        pub fn audio_sample_rate() -> f32;
        pub fn start_audio_input(
            on_samples: &js_sys::Function,
            on_status: &js_sys::Function,
            on_mic_state: &js_sys::Function,
        ) -> js_sys::Promise;
        pub fn stop_audio_input();
        pub fn audio_is_tx_active() -> bool;
        pub fn resume_mic_if_paused();
        pub fn play_audio_pcm(samples: &[f32], sample_rate: f32) -> f64;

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
