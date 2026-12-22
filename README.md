# Samvadam

A Rust-based, decentralized, offline-first messaging application inspired by [permissionlesstech/bitchat](https://github.com/permissionlesstech/bitchat), deployable directly to **GitHub Pages** as an offline-capable Rust + WASM PWA (`samvadam-web`) with an optional native Rust mesh node (`samvadam-node`).

## Features

- **Instant Transport Switching** (`Auto` | `Sound` | `Wi-Fi` | `Bluetooth` or `/mode <sound|wifi|ble|auto>`):
  - **Sound (Speaker + Microphone):** Pure-Rust CPFSK acoustic modem (`samvadam-core::acoustic`) with Hamming(8,4) FEC + CRC-16, supporting **Audible 4x4 MFSK** (`1.05–3.7 kHz`) and **Ultrasonic 4-FSK** (`16.1–17.6 kHz`). A short message takes about 7 s (audible) or 13 s (ultrasonic); private messages are confirmed and resent up to twice. Works completely offline browser-to-browser.
  - **Wi-Fi (Hotspot Host + Client Join):** Turn on a device Wi-Fi Hotspot, join peers to it, and connect P2P over **WebRTC DataChannels** (serverless LAN ICE, no internet required) paired via **QR code**, **Copy/Paste**, or **Sound chirp handshake** — or connect to `samvadam-node` WebSocket/UDP relay.
  - **Bluetooth (BLE Mesh):** Web Bluetooth GATT Central client in Chromium browsers + native BLE bridge in `samvadam-node` using a shared Samvadam GATT service profile.
- **Bitchat-Style Mesh & Security (`samvadam-core`):**
  - **Identity:** X25519 static keypair (`PeerId` = first 8 bytes of `SHA-256(pub)`) + Ed25519 signatures (TTL excluded so relays decrement hops cleanly).
  - **E2EE Private Messages:** `Noise_XX_25519_ChaChaPoly_SHA256` (`snow`) for forward-secret live sessions, plus one-shot ephemeral X25519 + ChaCha20-Poly1305 sealed envelopes for acoustic links.
  - **Controlled Flood Mesh:** TTL clamping, split-horizon, 1000-entry LRU deduplication, LZ4 compression (`lz4_flex`), and MTU-aware fragmentation/reassembly.
  - **IRC Vibes & Panic Wipe:** `/nick`, `/who`, `/msg`, `/slap`, `/mode`, `/join`, `/clear`, `/wipe`, `/help`, plus a **3-tap Panic Wipe** button.
- **Offline PWA:** Service Worker caches the WASM bundle on first visit so it launches without internet in hotspot/remote scenarios.

## Workspace Layout

- `crates/samvadam-core` — Pure-Rust protocol, crypto, mesh router, IRC parser, and acoustic modem DSP (shared by WASM & native).
- `crates/samvadam-web` — Leptos (CSR/WASM) PWA built with Trunk for GitHub Pages (`/samvadam/`).
- `crates/samvadam-node` — Optional native Rust CLI/relay node (Axum WebSocket hotspot relay, UDP LAN discovery, optional `btleplug` BLE support).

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
