# Samvadam

> **Work in Progress** — This project is under active development. Features and protocols may change or break as they are tested and refined.

A Rust-based, decentralized, offline-first messaging application inspired by [permissionlesstech/bitchat](https://github.com/permissionlesstech/bitchat), deployable directly to **GitHub Pages** as an offline-capable Rust + WASM PWA (`samvadam-web`) with an optional native Rust mesh node (`samvadam-node`).

## Features

- **Instant Transport Switching** (`Auto` | `Sound` | `Wi-Fi` | `Bluetooth` or `/mode <sound|wifi|ble|auto>`):
  - **Sound (Speaker + Microphone):** Pure-Rust CPFSK acoustic modem (`samvadam-core::acoustic`) with error correction + CRC-16. **Fast** (`1.0–5.2 kHz`, the default) sends a short message in about 2.6 s, **Audible 4x4 MFSK** (`1.05–3.7 kHz`) in about 7 s and holds up a little better in loud or echoing rooms, **Ultrasonic 4-FSK** (`16.1–17.6 kHz`) in about 13 s. Receivers always listen for all three; private messages are confirmed and resent up to twice. Works completely offline browser-to-browser.
  - **Wi-Fi (Hotspot Host + Client Join):** Turn on a device Wi-Fi Hotspot, join peers to it, and connect P2P over **WebRTC DataChannels** (serverless LAN ICE, no internet required) paired via **QR code**, **Copy/Paste**, or **Sound chirp handshake** — or open the page that `samvadam-node` serves on your network (see [Chat through a computer](#chat-through-a-computer)).
  - **Bluetooth (BLE Mesh):** Browsers can connect to a Bluetooth device but cannot be one, so two phones cannot pair directly. A Linux computer running `samvadam-node` offers the service, and phones with a Chromium browser connect to it. Safari and Firefox have no Web Bluetooth.
- **Bitchat-Style Mesh & Security (`samvadam-core`):**
  - **Identity:** X25519 static keypair (`PeerId` = first 8 bytes of `SHA-256(pub)`) + Ed25519 signatures (TTL excluded so relays decrement hops cleanly).
  - **E2EE Private Messages:** `Noise_XX_25519_ChaChaPoly_SHA256` (`snow`) for forward-secret live sessions, plus one-shot ephemeral X25519 + ChaCha20-Poly1305 sealed envelopes for acoustic links.
  - **Controlled Flood Mesh:** TTL clamping, split-horizon, 1000-entry LRU deduplication, LZ4 compression (`lz4_flex`), and MTU-aware fragmentation/reassembly.
  - **IRC Vibes & Panic Wipe:** `/nick`, `/who`, `/msg`, `/slap`, `/mode`, `/join`, `/clear`, `/wipe`, `/help`, plus a **3-tap Panic Wipe** button.
- **Offline PWA:** Service Worker caches the WASM bundle on first visit so it launches without internet in hotspot/remote scenarios.

## Workspace Layout

- `crates/samvadam-core` — Pure-Rust protocol, crypto, mesh router, IRC parser, and acoustic modem DSP (shared by WASM & native).
- `crates/samvadam-web` — Leptos (CSR/WASM) PWA built with Trunk for GitHub Pages (`/samvadam/`).
- `crates/samvadam-node` — Optional native Rust CLI/relay node (Axum WebSocket hotspot relay, UDP LAN discovery, web app hosting, optional Bluetooth service on Linux via `bluer`).

## Deploy to GitHub Pages

1. Push this repository to GitHub (e.g., `<username>/samvadam`) with default branch `main`.
2. In your GitHub repository go to **Settings -> Pages** and set **Source** to **GitHub Actions**.
3. Push to `main` (or trigger the **Deploy Samvadam to GitHub Pages** workflow manually).
4. Your app will be live at `https://<username>.github.io/samvadam/`.

## Run Locally

```bash
# Run core & native unit tests
cargo test -p samvadam-core -p samvadam-node

# Run native Wi-Fi hotspot relay & terminal IRC node
cargo run -p samvadam-node -- --nick alice --port 8765

# Build or serve the WASM web app locally (requires wasm32 target + trunk)
rustup target add wasm32-unknown-unknown
cargo install trunk
trunk serve --public-url "/"
```

## Chat Through a Computer

Browsers do not let an https page (such as GitHub Pages) use a plain `ws://` relay. Instead, the node serves the app itself:

```bash
trunk build --release
cargo run --release -p samvadam-node -- --nick pc
```

It prints an address such as `http://192.168.1.20:8765`. Open it on any device on the same Wi-Fi or hotspot, and it connects by itself. Browsers allow the microphone and Bluetooth only on https pages or `localhost`, so this page is for Wi-Fi chat.

For Bluetooth on Linux (needs BlueZ and the libdbus development files, `dbus` on Arch or `libdbus-1-dev` on Debian/Ubuntu):

```bash
cargo run --release -p samvadam-node --features ble -- --nick pc
```

Then open the https site in Chrome on a phone and press **Pair BLE**. Wi-Fi and Bluetooth users can talk to each other through the node.
