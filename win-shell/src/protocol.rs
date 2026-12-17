//! Wire types and binary frame encoding for the brain WebSocket protocol.
//!
//! Binary frame header (big-endian): u8 kind | f64 ts | u32 seq  = 13 bytes
//!   kind 1 = screen JPEG, kind 2 = PCM16 audio, kind 3 = agent voice
//!
//! JSON messages client→brain:  {"type": "...", "data": {...}}
//! JSON messages brain→client:  {"type": "...", "id": "evt_...", "session": "...", "ts": f64, "data": {...}}

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const FRAME_HEADER_SIZE: usize = 13;
pub const KIND_FRAME: u8 = 1;
pub const KIND_AUDIO: u8 = 2;

/// Pack the 13-byte binary frame header (big-endian).
pub fn encode_frame_header(kind: u8, ts: f64, seq: u32) -> [u8; FRAME_HEADER_SIZE] {
    let mut buf = [0u8; FRAME_HEADER_SIZE];
    buf[0] = kind;
    buf[1..9].copy_from_slice(&ts.to_be_bytes());
    buf[9..13].copy_from_slice(&seq.to_be_bytes());
    buf
}

/// Minimal JSON envelope the brain accepts from the client.
/// The first message (session.create) uses this format directly.
/// Subsequent messages also use this format; id/session/ts are ignored by the
/// brain's receive() so we can omit them.
#[derive(Serialize)]
pub struct ClientMsg<'a, T: Serialize> {
    #[serde(rename = "type")]
    pub kind: &'a str,
    pub data: T,
}

impl<'a, T: Serialize> ClientMsg<'a, T> {
    pub fn new(kind: &'a str, data: T) -> Self {
        Self { kind, data }
    }

    pub fn to_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string(self)?)
    }
}

/// A message received from the brain.
#[derive(Deserialize, Debug, Clone)]
pub struct BrainMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub session: Option<String>,
    pub data: Value,
}

/// Data of a brain→client `session.created` message.
#[derive(Deserialize, Debug)]
pub struct SessionCreatedData {
    pub session: String,
    pub brain: Option<String>,
    pub provider: Option<String>,
}

/// Data sent in `session.create`.
#[derive(Serialize)]
pub struct SessionCreateData {
    pub modes: Vec<&'static str>,
    pub mode: &'static str,
    pub platform: &'static str,
    pub displays: Vec<DisplayInfo>,
    pub capabilities: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Serialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Effective DPI (96 = 100 %, 192 = 200 %, etc.).
    pub dpi: u32,
}

impl Default for SessionCreateData {
    fn default() -> Self {
        Self {
            // Advertise drive+background; will act in dry-run until Day 2 act.rs is wired.
            modes: vec!["drive", "background", "dry-run"],
            mode: "dry-run",
            platform: "windows",
            displays: vec![DisplayInfo { id: 1, x: 0, y: 0, width: 1920, height: 1080, dpi: 96 }],
            capabilities: vec![],
            model: None,
        }
    }
}

/// Sent after each binary frame to register its metadata with the brain.
#[derive(Serialize)]
pub struct FrameMetaData {
    pub seq: u32,
    pub display: u32,
}
