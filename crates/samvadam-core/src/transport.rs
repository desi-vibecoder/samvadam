use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransportKind {
    Sound,
    Wifi,
    Bluetooth,
}

impl TransportKind {
    pub const ALL: [Self; 3] = [Self::Sound, Self::Wifi, Self::Bluetooth];

    pub fn mask_bit(self) -> u8 {
        match self {
            Self::Sound => 1 << 0,
            Self::Wifi => 1 << 1,
            Self::Bluetooth => 1 << 2,
        }
    }

    /// Maximum raw payload per frame before fragmentation.
    pub fn max_frame_bytes(self) -> usize {
        match self {
            Self::Sound => 200,
            Self::Bluetooth => 220,
            Self::Wifi => 16_384,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Sound => "Sound",
            Self::Wifi => "Wi-Fi",
            Self::Bluetooth => "BLE",
        }
    }

    pub fn short_tag(self) -> &'static str {
        match self {
            Self::Sound => "SND",
            Self::Wifi => "WIFI",
            Self::Bluetooth => "BLE",
        }
    }

    /// Priority order in Auto mode (higher-bandwidth/lower-latency first).
    pub fn priority(self) -> u8 {
        match self {
            Self::Wifi => 3,
            Self::Bluetooth => 2,
            Self::Sound => 1,
        }
    }
}

impl fmt::Display for TransportKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TransportMode {
    #[default]
    Auto,
    SoundOnly,
    WifiOnly,
    BluetoothOnly,
}

impl TransportMode {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "sound" | "audio" | "mic" | "speaker" => Some(Self::SoundOnly),
            "wifi" | "wi-fi" | "hotspot" | "lan" | "webrtc" => Some(Self::WifiOnly),
            "ble" | "bt" | "bluetooth" => Some(Self::BluetoothOnly),
            _ => None,
        }
    }

    pub fn allows(self, kind: TransportKind) -> bool {
        match self {
            Self::Auto => true,
            Self::SoundOnly => kind == TransportKind::Sound,
            Self::WifiOnly => kind == TransportKind::Wifi,
            Self::BluetoothOnly => kind == TransportKind::Bluetooth,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (Mesh)",
            Self::SoundOnly => "Sound",
            Self::WifiOnly => "Wi-Fi Hotspot",
            Self::BluetoothOnly => "Bluetooth",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundFrame {
    pub transport: TransportKind,
    /// Optional specific link/connection identifier (None = broadcast on that transport).
    pub exclude_link: Option<String>,
    pub target_link: Option<String>,
    pub bytes: Vec<u8>,
}
