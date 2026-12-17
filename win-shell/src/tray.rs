/// System-tray icon using raw Win32 Shell_NotifyIconW.
///
/// A hidden message-only window (HWND_MESSAGE) receives tray callbacks.
/// Right-click shows a popup menu:
///   "Freefall"  (grayed label)
///   ───────────
///   Quit
///
/// Call `spawn()` from the tokio main task; it starts a dedicated OS thread
/// that owns the Win32 message loop.
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use tokio::sync::mpsc;
use tracing::{info, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
    GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, HGDIOBJ, RGBQUAD,
};
use windows::core::BOOL;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, CW_USEDEFAULT,
    HWND_MESSAGE, ICONINFO, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN,
    TPM_RIGHTALIGN, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COMMAND, WM_DESTROY, WM_RBUTTONUP,
    WM_USER, WNDCLASSW,
};

use crate::ws_client::WsMessage;

const WM_TRAY: u32 = WM_USER + 1;
const TRAY_ID: u32 = 1;
const MENU_QUIT: usize = 100;

/// Spawn the tray thread.  Returns immediately; the icon appears when the thread registers it.
pub fn spawn(_tx: mpsc::Sender<WsMessage>) {
    std::thread::spawn(run_tray_thread);
}

fn run_tray_thread() {
    let class_name = wide("FreefallTrayClass\0");

    // Register window class
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    let atom = unsafe { RegisterClassW(&wc) };
    if atom == 0 {
        warn!("tray: RegisterClassW failed");
        return;
    }

    // Message-only window (HWND_MESSAGE parent = no visible UI, no taskbar entry)
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(wide("FreefallTray\0").as_ptr()),
            WINDOW_STYLE(0),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    };
    let hwnd = match hwnd {
        Ok(h) if !h.0.is_null() => h,
        _ => {
            warn!("tray: CreateWindowExW failed");
            return;
        }
    };

    let icon = unsafe { create_freefall_icon() };

    let mut tip = [0u16; 128];
    for (i, c) in "Freefall\0".encode_utf16().enumerate() {
        if i < tip.len() {
            tip[i] = c;
        }
    }

    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        szTip: tip,
        ..Default::default()
    };

    if unsafe { Shell_NotifyIconW(NIM_ADD, std::ptr::addr_of!(nid)) }.as_bool() {
        info!("tray: icon added");
    } else {
        warn!("tray: Shell_NotifyIconW NIM_ADD failed");
    }

    // Win32 message loop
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

    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, std::ptr::addr_of!(nid)) };
    if !icon.0.is_null() {
        let _ = unsafe { DestroyIcon(icon) };
    }
    info!("tray: icon removed");
}

/// Build a 32×32 indigo circle HICON entirely from GDI primitives — no .ico file needed.
///
/// Pixel format: 32-bit BI_RGB DIB, stored as BGRA in memory.
/// As a u32 (little-endian): (A<<24)|(R<<16)|(G<<8)|B.
/// Freefall indigo #4F46E5 → 0xFF4F46E5 (A=255, R=79, G=70, B=229).
/// Outside the circle: 0x00000000 (fully transparent).
/// Windows reads the alpha byte from 32-bit BI_RGB bitmaps when creating icons.
unsafe fn create_freefall_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    use windows::Win32::UI::WindowsAndMessaging::HICON;

    let size = 32i32;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // top-down: row 0 = top of image
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0, // BI_RGB
            ..Default::default()
        },
        bmiColors: [RGBQUAD::default()],
    };

    let screen_dc = GetDC(None);
    let mem_dc = CreateCompatibleDC(Some(screen_dc));

    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let hbm_color = match CreateDIBSection(
        Some(mem_dc),
        &bmi,
        DIB_RGB_COLORS,
        &mut bits,
        Some(HANDLE::default()),
        0,
    ) {
        Ok(h) => h,
        Err(e) => {
            warn!("tray: CreateDIBSection failed: {e}");
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return HICON::default();
        }
    };

    // Write pixel data: indigo circle, transparent outside.
    if !bits.is_null() {
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (size * size) as usize);
        let cx = size / 2;
        let cy = size / 2;
        let r = (size / 2 - 1) as i64;
        for y in 0..size {
            for x in 0..size {
                let dx = (x - cx) as i64;
                let dy = (y - cy) as i64;
                // Inside circle: Freefall indigo with full alpha
                // 0xFF4F46E5 = A=255, R=79, G=70, B=229 stored as [B=229, G=70, R=79, A=255]
                pixels[(y * size + x) as usize] =
                    if dx * dx + dy * dy <= r * r { 0xFF4F46E5u32 } else { 0 };
            }
        }
    }

    // Mask: all black (0x00) → icon pixels use color-bitmap alpha for transparency.
    // CreateBitmap returns HBITMAP directly (no Result) in windows-rs 0.60.
    let mask_bytes = vec![0u8; ((size * size + 7) / 8) as usize];
    let hbm_mask = CreateBitmap(size, size, 1, 1, Some(mask_bytes.as_ptr() as *const _));
    if hbm_mask.0.is_null() {
        warn!("tray: CreateBitmap returned null");
        let _ = DeleteObject(HGDIOBJ(hbm_color.0 as *mut _));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        return HICON::default();
    }

    let icon_info = ICONINFO {
        fIcon: BOOL(1), // TRUE = icon (not cursor)
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: hbm_mask,
        hbmColor: hbm_color,
    };
    let icon = CreateIconIndirect(&icon_info).unwrap_or_default();

    let _ = DeleteObject(HGDIOBJ(hbm_color.0 as *mut _));
    let _ = DeleteObject(HGDIOBJ(hbm_mask.0 as *mut _));
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(None, screen_dc);

    if icon.0.is_null() {
        warn!("tray: CreateIconIndirect returned null — icon may not appear");
    } else {
        info!("tray: custom indigo circle icon created");
    }

    icon
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            // Low word of lparam = mouse message type
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_RBUTTONUP {
                show_context_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if id == MENU_QUIT {
                info!("tray: Quit selected");
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn show_context_menu(hwnd: HWND) {
    let menu = unsafe { CreatePopupMenu() }.unwrap_or_default();
    if menu.0.is_null() {
        return;
    }

    unsafe {
        let _ = AppendMenuW(
            menu,
            MF_STRING | MF_GRAYED,
            0,
            PCWSTR(wide("Freefall\0").as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR(std::ptr::null::<u16>()));
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, PCWSTR(wide("Quit\0").as_ptr()));
    }

    // Bring window to foreground so the menu receives keyboard focus (Win32 requirement)
    let _ = unsafe { SetForegroundWindow(hwnd) };

    let mut pt = POINT { x: 0, y: 0 };
    let _ = unsafe { GetCursorPos(&mut pt) };

    unsafe {
        let _ = TrackPopupMenu(
            menu,
            TPM_RIGHTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().collect()
}
