/// Transparent top-level overlay window for the Freefall companion UI.
///
/// # What it shows
/// - **Companion dot** (bottom-right corner, 48 × 48 px):
///   yellow = idle, green = agent active
/// - **Speech bubble** (above dot, auto-hides after 5 s):
///   triggered by `OverlayCmd::Say`
/// - **Confirm dialog** (`MessageBoxW`):
///   triggered by `OverlayCmd::Confirm`; returns `true` = Yes
///
/// # Thread model
/// The window lives on a dedicated OS thread (message loop required for WM_TIMER,
/// WM_PAINT, etc.).  Callers on other threads use `overlay::send(cmd)` which
/// enqueues the command and posts `WM_APP` to wake the WNDPROC.
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use tokio::sync::oneshot;
use tracing::{info, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse, EndPaint,
    FillRect, InvalidateRect, RoundRect, SelectObject, SetBkMode, SetTextColor,
    DT_CENTER, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, HGDIOBJ, PAINTSTRUCT, PS_NULL,
    BACKGROUND_MODE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetMessageW,
    GetSystemMetrics, KillTimer, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, ShowWindow, TranslateMessage,
    LWA_COLORKEY, MB_ICONQUESTION, MB_YESNO, MSG, SM_CXSCREEN, SM_CYSCREEN,
    SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WNDCLASSW,
    WM_APP, WM_DESTROY, WM_PAINT, WM_TIMER,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};

/// Commands sent to the overlay from other threads.
pub enum OverlayCmd {
    /// Show a speech bubble above the dot for 5 s.
    Say(String),
    /// Show a Yes/No dialog; reply is sent back via `tx`.
    Confirm {
        question: String,
        tx: oneshot::Sender<bool>,
    },
    /// Change dot colour: green = active, yellow = idle.
    SetActive(bool),
    /// Update small status label above the dot.
    SetLabel(String),
}

// HWND is a raw pointer; store it as usize for atomic cross-thread access.
static OVERLAY_HWND: AtomicUsize = AtomicUsize::new(0);

static CMD_QUEUE: OnceLock<Mutex<VecDeque<OverlayCmd>>> = OnceLock::new();

fn queue() -> &'static Mutex<VecDeque<OverlayCmd>> {
    CMD_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Enqueue a command and wake the overlay thread.  No-op if the thread hasn't started.
pub fn send(cmd: OverlayCmd) {
    if let Ok(mut q) = queue().lock() {
        q.push_back(cmd);
    }
    let hwnd_val = OVERLAY_HWND.load(Ordering::Acquire);
    if hwnd_val != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_val as *mut _)),
                WM_APP,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// Spawn the overlay OS thread and return immediately.
pub fn spawn() {
    std::thread::spawn(run_overlay_thread);
}

// ─── thread-local overlay render state ───────────────────────────────────────

thread_local! {
    static SAY_TEXT: RefCell<Option<String>> = RefCell::new(None);
    static IS_ACTIVE: RefCell<bool> = RefCell::new(false);
    static STATUS_LABEL: RefCell<String> = RefCell::new(String::new());
}

const TIMER_BUBBLE: usize = 1;

/// RGB(1, 2, 3) — unlikely to appear in real screen content.
/// Any pixel painted this colour becomes see-through (LWA_COLORKEY).
const TRANSPARENT_KEY: COLORREF = COLORREF(0x00030201); // 0x00BBGGRR

fn run_overlay_thread() {
    let class_name = wide("FreefallOverlayClass\0");

    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        warn!("overlay: RegisterClassW failed");
        return;
    }

    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };

    // Click-through (WS_EX_TRANSPARENT) + always-on-top + no taskbar entry
    let ex_style: WINDOW_EX_STYLE =
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;

    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(wide("Freefall Overlay\0").as_ptr()),
            WS_POPUP,
            0,
            0,
            screen_w,
            screen_h,
            None,
            None,
            None,
            None,
        )
    };
    let hwnd = match hwnd {
        Ok(h) if !h.0.is_null() => h,
        _ => {
            warn!("overlay: CreateWindowExW failed");
            return;
        }
    };

    unsafe {
        // Pixels painted TRANSPARENT_KEY will be invisible; everything else draws normally.
        if let Err(e) = SetLayeredWindowAttributes(hwnd, TRANSPARENT_KEY, 0, LWA_COLORKEY) {
            warn!("overlay: SetLayeredWindowAttributes: {e}");
        }
        // Show without stealing focus (NOACTIVATE)
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        // Exclude the HUD from screen capture so our WGC capture doesn't see it.
        if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
            warn!("overlay: SetWindowDisplayAffinity: {e}");
        }
    }

    OVERLAY_HWND.store(hwnd.0 as usize, Ordering::Release);
    info!("overlay: live ({}×{})", screen_w, screen_h);

    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    OVERLAY_HWND.store(0, Ordering::Release);
    info!("overlay: thread exiting");
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP => {
            let cmds: Vec<OverlayCmd> = {
                match queue().lock() {
                    Ok(mut q) => q.drain(..).collect(),
                    Err(_) => return LRESULT(0),
                }
            };
            let mut need_repaint = false;
            for cmd in cmds {
                match cmd {
                    OverlayCmd::Say(text) => {
                        SAY_TEXT.with(|s| *s.borrow_mut() = Some(text));
                        // Auto-hide after 5 s
                        SetTimer(Some(hwnd), TIMER_BUBBLE, 5_000, None);
                        need_repaint = true;
                    }
                    OverlayCmd::Confirm { question, tx } => {
                        // MessageBoxW re-enters its own message loop internally, so
                        // WM_TIMER / WM_PAINT still fire while it is open.
                        let title = wide("Freefall\0");
                        let q_wide = wide(&format!("{question}\0"));
                        let result = MessageBoxW(
                            Some(hwnd),
                            PCWSTR(q_wide.as_ptr()),
                            PCWSTR(title.as_ptr()),
                            MB_YESNO | MB_ICONQUESTION,
                        );
                        // IDYES = MESSAGEBOX_RESULT(6)
                        let _ = tx.send(result.0 == 6);
                    }
                    OverlayCmd::SetActive(active) => {
                        IS_ACTIVE.with(|a| *a.borrow_mut() = active);
                        need_repaint = true;
                    }
                    OverlayCmd::SetLabel(label) => {
                        STATUS_LABEL.with(|l| *l.borrow_mut() = label);
                        need_repaint = true;
                    }
                }
            }
            if need_repaint {
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_BUBBLE {
                SAY_TEXT.with(|s| *s.borrow_mut() = None);
                let _ = KillTimer(Some(hwnd), TIMER_BUBBLE);
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };

    // ── Transparent background ────────────────────────────────────────────────
    let mut client = RECT::default();
    unsafe { let _ = GetClientRect(hwnd, &mut client); }
    let bg_brush = unsafe { CreateSolidBrush(TRANSPARENT_KEY) };
    unsafe { FillRect(hdc, &client, bg_brush); }
    unsafe { let _ = DeleteObject(HGDIOBJ(bg_brush.0)); }

    // ── Companion dot: 48×48, bottom-right, 16 px margin ─────────────────────
    let is_active = IS_ACTIVE.with(|a| *a.borrow());
    // COLORREF = 0x00BBGGRR
    let dot_color = if is_active {
        COLORREF(0x0000CC00) // green  R=0,   G=204, B=0
    } else {
        COLORREF(0x0000CCFF) // yellow R=255, G=204, B=0
    };
    let dot_brush = unsafe { CreateSolidBrush(dot_color) };
    let null_pen = unsafe { CreatePen(PS_NULL, 0, COLORREF(0)) };
    unsafe {
        let old_b = SelectObject(hdc, HGDIOBJ(dot_brush.0));
        let old_p = SelectObject(hdc, HGDIOBJ(null_pen.0));
        let _ = Ellipse(
            hdc,
            client.right - 64,
            client.bottom - 64,
            client.right - 16,
            client.bottom - 16,
        );
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(dot_brush.0));
        let _ = DeleteObject(HGDIOBJ(null_pen.0));
    }

    // ── Status label (small text above dot) ──────────────────────────────────
    let label = STATUS_LABEL.with(|l| l.borrow().clone());
    if !label.is_empty() {
        let mut lw: Vec<u16> = label.encode_utf16().collect();
        let mut lr = RECT {
            left: client.right - 320,
            top: client.bottom - 80,
            right: client.right - 68,
            bottom: client.bottom - 68,
        };
        unsafe {
            SetBkMode(hdc, BACKGROUND_MODE(1)); // TRANSPARENT
            SetTextColor(hdc, COLORREF(0x00FFFFFF));
            DrawTextW(hdc, &mut lw, &mut lr as *mut _, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
    }

    // ── Speech bubble (rounded rect + wrapped text, above dot) ───────────────
    let say_text = SAY_TEXT.with(|s| s.borrow().clone());
    if let Some(text) = say_text {
        let bubble_rect = RECT {
            left: client.right - 320,
            top: client.bottom - 170,
            right: client.right - 16,
            bottom: client.bottom - 72,
        };
        let bubble_brush = unsafe { CreateSolidBrush(COLORREF(0x00222222)) };
        let null_pen2 = unsafe { CreatePen(PS_NULL, 0, COLORREF(0)) };
        unsafe {
            let old_b = SelectObject(hdc, HGDIOBJ(bubble_brush.0));
            let old_p = SelectObject(hdc, HGDIOBJ(null_pen2.0));
            let _ = RoundRect(
                hdc,
                bubble_rect.left,
                bubble_rect.top,
                bubble_rect.right,
                bubble_rect.bottom,
                12,
                12,
            );
            SelectObject(hdc, old_b);
            SelectObject(hdc, old_p);
            let _ = DeleteObject(HGDIOBJ(bubble_brush.0));
            let _ = DeleteObject(HGDIOBJ(null_pen2.0));
        }
        let mut tw: Vec<u16> = text.encode_utf16().collect();
        let mut tr = RECT {
            left: bubble_rect.left + 10,
            top: bubble_rect.top + 8,
            right: bubble_rect.right - 10,
            bottom: bubble_rect.bottom - 8,
        };
        unsafe {
            SetBkMode(hdc, BACKGROUND_MODE(1)); // TRANSPARENT
            SetTextColor(hdc, COLORREF(0x00FFFFFF));
            DrawTextW(hdc, &mut tw, &mut tr as *mut _, DT_WORDBREAK);
        }
    }

    unsafe { EndPaint(hwnd, &ps); }
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().collect()
}
