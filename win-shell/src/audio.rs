//! WASAPI microphone capture → PCM16 binary frames → brain WebSocket.
//!
//! Target format: 16 kHz, mono, 16-bit signed PCM.
//! Windows auto-converts from the mic's native format via
//! AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, so any mic works without manual resampling.
//!
//! Thread model: runs on a dedicated OS thread (COM apartment required).
//! Dropping `AudioHandle` sets a stop flag; the capture thread exits within ~30 ms.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};

use crate::{protocol::KIND_AUDIO, ws_client::WsMessage};

const TARGET_SAMPLE_RATE: u32 = 16_000;
const TARGET_CHANNELS: u16 = 1;
const TARGET_BITS: u16 = 16;

// 100 ms in 100-nanosecond units
const BUFFER_DURATION_HNS: i64 = 1_000_000;

// AUDCLNT_STREAMFLAGS raw values (windows-rs may expose them as typed or u32)
const AUTOCONVERT_PCM: u32 = 0x8000_0000;
const SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;

// AUDCLNT_BUFFERFLAGS_SILENT bit — replace captured data with zeros
const BUFFERFLAGS_SILENT: u32 = 0x2;

/// Drop to stop the capture thread.
pub struct AudioHandle {
    stop: Arc<AtomicBool>,
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Start capturing the default microphone. Returns immediately; capture runs in background.
pub fn start_capture(tx: mpsc::Sender<WsMessage>) -> AudioHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();

    std::thread::Builder::new()
        .name("wasapi-capture".into())
        .spawn(move || {
            if let Err(e) = capture_loop(tx, stop2) {
                warn!("wasapi capture error: {e:#}");
            }
        })
        .expect("spawn wasapi-capture thread");

    AudioHandle { stop }
}

fn capture_loop(tx: mpsc::Sender<WsMessage>, stop: Arc<AtomicBool>) -> Result<()> {
    // Each OS thread that uses COM/WinRT must call CoInitializeEx.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() };

    // ── Device enumeration ────────────────────────────────────────────────────
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .context("CoCreateInstance IMMDeviceEnumerator")?;

    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) }
        .context("GetDefaultAudioEndpoint (mic)")?;

    // ── Activate IAudioClient ─────────────────────────────────────────────────
    let client: IAudioClient =
        unsafe { device.Activate(CLSCTX_ALL, None) }.context("Activate IAudioClient")?;

    // ── Configure: 16 kHz mono PCM16 (Windows resamples from native format) ──
    let block_align = TARGET_CHANNELS * (TARGET_BITS / 8);
    let fmt = WAVEFORMATEX {
        wFormatTag: 1, // WAVE_FORMAT_PCM
        nChannels: TARGET_CHANNELS,
        nSamplesPerSec: TARGET_SAMPLE_RATE,
        wBitsPerSample: TARGET_BITS,
        nBlockAlign: block_align,
        nAvgBytesPerSec: TARGET_SAMPLE_RATE * block_align as u32,
        cbSize: 0,
    };

    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUTOCONVERT_PCM | SRC_DEFAULT_QUALITY,
            BUFFER_DURATION_HNS,
            0,
            &fmt,
            None,
        )
    }
    .context("IAudioClient::Initialize")?;

    let capture: IAudioCaptureClient =
        unsafe { client.GetService() }.context("GetService IAudioCaptureClient")?;

    unsafe { client.Start() }.context("IAudioClient::Start")?;
    info!("wasapi: mic capture started (16 kHz mono PCM16)");

    let mut seq: u32 = 0;

    while !stop.load(Ordering::Acquire) {
        // Sleep a little less than half the buffer duration to stay ahead.
        std::thread::sleep(Duration::from_millis(30));

        // Drain all available packets — recommended WASAPI pattern.
        loop {
            let packet_frames = match unsafe { capture.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) => {
                    warn!("wasapi GetNextPacketSize: {e}");
                    break;
                }
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut frames: u32 = 0;
            let mut flags: u32 = 0;

            if let Err(e) = unsafe {
                capture.GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
            } {
                warn!("wasapi GetBuffer: {e}");
                break;
            }

            let byte_len = frames as usize * block_align as usize;

            let pcm: Vec<u8> = if flags & BUFFERFLAGS_SILENT != 0 || data_ptr.is_null() {
                vec![0u8; byte_len]
            } else {
                unsafe { std::slice::from_raw_parts(data_ptr, byte_len) }.to_vec()
            };

            if let Err(e) = unsafe { capture.ReleaseBuffer(frames) } {
                warn!("wasapi ReleaseBuffer: {e}");
                break;
            }

            if pcm.is_empty() {
                continue;
            }

            // Build binary frame: 13-byte header + raw PCM bytes
            seq = seq.wrapping_add(1).max(1);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();

            let header = crate::protocol::encode_frame_header(KIND_AUDIO, ts, seq);
            let mut frame = Vec::with_capacity(header.len() + pcm.len());
            frame.extend_from_slice(&header);
            frame.extend_from_slice(&pcm);

            let _ = tx.try_send(WsMessage::Binary(frame));
            debug!(seq, bytes = byte_len, "audio frame sent");
        }
    }

    unsafe { client.Stop() }.context("IAudioClient::Stop")?;
    info!("wasapi: mic capture stopped");
    Ok(())
}
