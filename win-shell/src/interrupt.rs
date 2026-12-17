//! Drive-mode interrupt: fires `{"type":"interrupt","data":{}}` to the brain
//! the first time the user clicks, scrolls, or presses a key while an agent
//! task is running.
//!
//! Thread model: WH_MOUSE_LL and WH_KEYBOARD_LL callbacks must run on the
//! thread that called SetWindowsHookExW; that thread pumps Win32 messages via
//! GetMessageW.  Interrupt state is shared via two AtomicBools and an OnceLock.

use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use tokio::sync::mpsc;
use tracing::{info, warn};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HHOOK, MSG, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
};

use crate::ws_client::WsMessage;

static TX: OnceLock<mpsc::Sender<WsMessage>> = OnceLock::new();
/// True while an agent task is running and user input should fire an interrupt.
static ACTIVE: AtomicBool = AtomicBool::new(false);
// Raw hook handles stored as usize so they can be read inside hook callbacks.
static MOUSE_HOOK: AtomicUsize = AtomicUsize::new(0);
static KB_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Enable or disable interrupt monitoring.
/// Called from main.rs whenever `task.updated` arrives.
pub fn set_active(active: bool) {
    ACTIVE.store(active, Ordering::Release);
    if active {
        info!("interrupt: monitoring active (drive mode)");
    }
}

/// Spawn the hook OS-thread and store the WebSocket sender.
pub fn spawn(tx: mpsc::Sender<WsMessage>) {
    TX.set(tx).ok();
    std::thread::Builder::new()
        .name("interrupt-hook".into())
        .spawn(hook_thread)
        .expect("spawn interrupt-hook thread");
}

fn hook_thread() {
    let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0) };
    match &mouse {
        Ok(h) => {
            MOUSE_HOOK.store(h.0 as usize, Ordering::Release);
            info!("interrupt: WH_MOUSE_LL installed");
        }
        Err(e) => warn!("interrupt: WH_MOUSE_LL failed: {e}"),
    }

    let kb = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), None, 0) };
    match &kb {
        Ok(h) => {
            KB_HOOK.store(h.0 as usize, Ordering::Release);
            info!("interrupt: WH_KEYBOARD_LL installed");
        }
        Err(e) => warn!("interrupt: WH_KEYBOARD_LL failed: {e}"),
    }

    // Pump messages — required for low-level hooks to fire.
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Ok(h) = mouse {
        let _ = unsafe { UnhookWindowsHookEx(h) };
    }
    if let Ok(h) = kb {
        let _ = unsafe { UnhookWindowsHookEx(h) };
    }
}

unsafe extern "system" fn mouse_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode >= 0 && ACTIVE.load(Ordering::Acquire) {
        // Skip WM_MOUSEMOVE (0x0200); only button/wheel events interrupt.
        const WM_MOUSEMOVE: usize = 0x0200;
        if wparam.0 != WM_MOUSEMOVE {
            fire_interrupt();
        }
    }
    let raw = MOUSE_HOOK.load(Ordering::Acquire);
    let hook = if raw != 0 { Some(HHOOK(raw as *mut _)) } else { None };
    CallNextHookEx(hook, ncode, wparam, lparam)
}

unsafe extern "system" fn kb_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode >= 0 && ACTIVE.load(Ordering::Acquire) {
        // Only fire on key-down, not key-up.
        const WM_KEYDOWN: usize = 0x0100;
        const WM_SYSKEYDOWN: usize = 0x0104;
        if wparam.0 == WM_KEYDOWN || wparam.0 == WM_SYSKEYDOWN {
            fire_interrupt();
        }
    }
    let raw = KB_HOOK.load(Ordering::Acquire);
    let hook = if raw != 0 { Some(HHOOK(raw as *mut _)) } else { None };
    CallNextHookEx(hook, ncode, wparam, lparam)
}

/// Send the interrupt message once, then disable until the next task.
fn fire_interrupt() {
    if ACTIVE
        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        if let Some(tx) = TX.get() {
            let msg = r#"{"type":"interrupt","data":{}}"#.to_string();
            let _ = tx.try_send(WsMessage::Text(msg));
            info!("interrupt: sent to brain");
        }
    }
}
