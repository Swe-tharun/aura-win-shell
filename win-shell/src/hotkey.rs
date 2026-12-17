//! Global hotkey registration and message pump.
//!
//! Keys:
//!   Ctrl+Space  — push-to-talk: captures mic via WASAPI, streams PCM16 to brain,
//!                 ends when Ctrl or Space is released (or Esc is pressed).
//!   Esc × 2    — sends computer.input.nack {scope:"escape"} to cancel the brain's task.
//!
//! PTT key-up detection: RegisterHotKey only fires key-down (WM_HOTKEY).
//! A "ptt-session" thread polls GetAsyncKeyState every 30 ms until the keys
//! are released, then stops capture and sends input.audio.end.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{info, warn};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_CONTROL,
    MOD_NOREPEAT,
};
use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};

use crate::ws_client::WsMessage;

const HK_PTT: i32 = 1; // Ctrl+Space
const HK_ESC: i32 = 2; // Esc (no modifier)

const VK_SPACE: u32 = 0x20;
const VK_ESCAPE: u32 = 0x1B;

// Both left and right control keys
const VK_LCONTROL: i32 = 0xA2;
const VK_RCONTROL: i32 = 0xA3;

const DOUBLE_ESC_MS: u64 = 1_000;

/// Set while PTT is active to prevent double-starts.
static PTT_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Spawn the hotkey OS thread.
pub fn spawn(tx: mpsc::Sender<WsMessage>) {
    std::thread::spawn(move || run_hotkey_thread(tx));
}

fn run_hotkey_thread(tx: mpsc::Sender<WsMessage>) {
    let ok_ptt =
        unsafe { RegisterHotKey(None, HK_PTT, MOD_CONTROL | MOD_NOREPEAT, VK_SPACE) };
    if ok_ptt.is_err() {
        warn!("RegisterHotKey Ctrl+Space failed — another app may own it");
    } else {
        info!("hotkey: Ctrl+Space registered (PTT)");
    }

    let ok_esc =
        unsafe { RegisterHotKey(None, HK_ESC, HOT_KEY_MODIFIERS(0), VK_ESCAPE) };
    if ok_esc.is_err() {
        warn!("RegisterHotKey Esc failed");
    } else {
        info!("hotkey: Esc registered (double-press = cancel task)");
    }

    let mut last_esc: Option<Instant> = None;
    let mut msg = MSG::default();

    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }

        if msg.message == WM_HOTKEY {
            match msg.wParam.0 as i32 {
                HK_PTT => {
                    // compare_exchange: only proceed if PTT was false (not already active)
                    if PTT_ACTIVE
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                    {
                        continue;
                    }
                    info!("PTT start");
                    start_ptt_session(tx.clone());
                }
                HK_ESC => {
                    let now = Instant::now();
                    let is_double = last_esc
                        .map(|t| now.duration_since(t) < Duration::from_millis(DOUBLE_ESC_MS))
                        .unwrap_or(false);

                    if is_double {
                        info!("hotkey: double-Esc → computer.input.nack");
                        last_esc = None;
                        let nack = serde_json::json!({
                            "type": "computer.input.nack",
                            "data": {"scope": "escape"}
                        });
                        let _ = tx.blocking_send(WsMessage::Text(nack.to_string()));
                    } else {
                        last_esc = Some(now);
                    }
                }
                _ => {}
            }
        }
    }

    unsafe {
        let _ = UnregisterHotKey(None, HK_PTT);
        let _ = UnregisterHotKey(None, HK_ESC);
    }
}

/// Start a PTT session on a background thread:
/// 1. Open WASAPI mic capture.
/// 2. Poll until Ctrl+Space released (or Esc pressed).
/// 3. Drop AudioHandle (stops capture), send input.audio.end.
fn start_ptt_session(tx: mpsc::Sender<WsMessage>) {
    std::thread::Builder::new()
        .name("ptt-session".into())
        .spawn(move || {
            let handle = crate::audio::start_capture(tx.clone());

            // Wait for Ctrl or Space to be released, or Esc pressed.
            loop {
                std::thread::sleep(Duration::from_millis(30));
                let space_held = key_held(VK_SPACE as i32);
                let ctrl_held = key_held(VK_LCONTROL) || key_held(VK_RCONTROL);
                let esc_held = key_held(VK_ESCAPE as i32);

                if !space_held || !ctrl_held || esc_held {
                    break;
                }
            }

            // Drop AudioHandle → sets stop flag → wasapi thread exits within ~30 ms.
            drop(handle);

            let end_msg = serde_json::json!({
                "type": "input.audio.end",
                "data": {}
            })
            .to_string();
            let _ = tx.blocking_send(WsMessage::Text(end_msg));
            info!("PTT end");

            PTT_ACTIVE.store(false, Ordering::Release);
        })
        .expect("spawn ptt-session thread");
}

/// True while the given virtual key code is physically held down.
#[inline]
fn key_held(vk: i32) -> bool {
    (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0
}
