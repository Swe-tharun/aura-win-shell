//! TOML configuration file loader.
//!
//! Looks for `freefall.toml` in:
//!   1. The directory containing the running exe
//!   2. The current working directory
//!
//! All fields are optional; missing fields fall back to defaults.

use std::path::PathBuf;

use serde::Deserialize;
use tracing::info;

#[derive(Deserialize, Default, Debug, Clone)]
pub struct Config {
    #[serde(default)]
    pub brain: BrainConfig,
    #[serde(default)]
    pub capture: CaptureConfig,
    #[serde(default)]
    pub audio: AudioConfig,
}

#[derive(Deserialize, Debug, Clone)]
pub struct BrainConfig {
    /// WebSocket URL to connect to. Default: ws://127.0.0.1:8765/v1/session
    pub url: Option<String>,
    /// Model hint passed in session.create (e.g. "gpt-4o", "gemini-2.0-flash").
    pub model: Option<String>,
    /// Credential Manager key name for the primary API key.
    pub api_key_name: Option<String>,
}

impl Default for BrainConfig {
    fn default() -> Self {
        Self {
            url: None,
            model: None,
            api_key_name: None,
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct CaptureConfig {
    /// Target frames per second for screen capture (1-60). Default: 30.
    pub fps: Option<u32>,
    /// JPEG quality (1-100). Default: 80.
    pub jpeg_quality: Option<u8>,
    /// Maximum width to scale frames down to. Default: 1280.
    pub max_width: Option<u32>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self { fps: None, jpeg_quality: None, max_width: None }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct AudioConfig {
    /// Sample rate for microphone capture. Default: 16000.
    pub sample_rate: Option<u32>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self { sample_rate: None }
    }
}

/// Load config from the first `freefall.toml` found, or return defaults.
pub fn load() -> Config {
    for dir in candidate_dirs() {
        let path = dir.join("freefall.toml");
        if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(text) => match toml::from_str::<Config>(&text) {
                    Ok(cfg) => {
                        info!("config: loaded from {}", path.display());
                        return cfg;
                    }
                    Err(e) => {
                        tracing::warn!("config: parse error in {}: {e}", path.display());
                    }
                },
                Err(e) => {
                    tracing::warn!("config: read error {}: {e}", path.display());
                }
            }
        }
    }
    Config::default()
}

fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    dirs
}
