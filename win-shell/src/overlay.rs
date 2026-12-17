//! Transparent top-level overlay using UpdateLayeredWindow for per-pixel alpha.
//!
//! # What it shows
//! - **Companion dot** (bottom-right, 48×48 px): yellow = idle, green = active
//! - **Status label** (small text above dot, auto-hides after 5 s)
//! - **Speech bubble** (above dot, semi-transparent dark, auto-hides after 5 s)
//! - **Confirm dialog** (MessageBoxW, modal)
//!
//! # Why UpdateLayeredWindow
//! Unlike SetLayeredWindowAttributes(LWA_COLORKEY), UpdateLayeredWindow supports
//! per-pixel alpha (BLENDFUNCTION with AC_SRC_ALPHA), giving proper transparency
//! and smooth edges rather than a colorkey hack. The window is excluded from
//! WGC capture via SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE).
//!
//! # Thread model
//! The window lives on a dedicated OS thread (message loop required for WM_TIMER).
//! Callers on other threads use `overlay::send(cmd)`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use tokio::sync::oneshot;
use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
    GetDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    HGDIOBJ,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW,
    GetSystemMetrics, KillTimer, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetTimer, SetWindowDisplayAffinity, ShowWindow, TranslateMessage, UpdateLayeredWindow,
    MB_ICONQUESTION, MB_YESNO, MSG, SM_CXSCREEN, SM_CYSCREEN,
    SW_SHOWNOACTIVATE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WNDCLASSW,
    WM_APP, WM_DESTROY, WM_TIMER,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};
use windows::core::PCWSTR;

pub enum OverlayCmd {
    Say(String),
    Confirm { question: String, tx: oneshot::Sender<bool> },
    SetActive(bool),
    SetLabel(String),
}

static OVERLAY_HWND: AtomicUsize = AtomicUsize::new(0);
static CMD_QUEUE: OnceLock<Mutex<VecDeque<OverlayCmd>>> = OnceLock::new();

fn queue() -> &'static Mutex<VecDeque<OverlayCmd>> {
    CMD_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

pub fn send(cmd: OverlayCmd) {
    if let Ok(mut q) = queue().lock() {
        q.push_back(cmd);
    }
    let hwnd_val = OVERLAY_HWND.load(Ordering::Acquire);
    if hwnd_val != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd_val as *mut _)), WM_APP, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn spawn() {
    std::thread::spawn(run_overlay_thread);
}

// ─── thread-local render state ───────────────────────────────────────────────

thread_local! {
    static SAY_TEXT: RefCell<Option<String>> = RefCell::new(None);
    static IS_ACTIVE: RefCell<bool> = RefCell::new(false);
    static STATUS_LABEL: RefCell<String> = RefCell::new(String::new());
}

const TIMER_BUBBLE: usize = 1;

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

    let ex_style: WINDOW_EX_STYLE =
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;

    let hwnd = unsafe {
        CreateWindowExW(
            ex_style, PCWSTR(class_name.as_ptr()),
            PCWSTR(wide("Freefall Overlay\0").as_ptr()),
            WS_POPUP, 0, 0, screen_w, screen_h, None, None, None, None,
        )
    };
    let hwnd = match hwnd {
        Ok(h) if !h.0.is_null() => h,
        _ => { warn!("overlay: CreateWindowExW failed"); return; }
    };

    unsafe {
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
            warn!("overlay: SetWindowDisplayAffinity: {e}");
        }
    }

    // Initial draw (empty / transparent)
    update_layered(hwnd, screen_w, screen_h);

    OVERLAY_HWND.store(hwnd.0 as usize, Ordering::Release);
    info!("overlay: live ({}×{}) [UpdateLayeredWindow]", screen_w, screen_h);

    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 { break; }
        unsafe { TranslateMessage(&msg); DispatchMessageW(&msg); }
    }
    OVERLAY_HWND.store(0, Ordering::Release);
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
                        SetTimer(Some(hwnd), TIMER_BUBBLE, 5_000, None);
                        need_repaint = true;
                    }
                    OverlayCmd::Confirm { question, tx } => {
                        let title = wide("Freefall\0");
                        let q_wide = wide(&format!("{question}\0"));
                        let result = MessageBoxW(
                            Some(hwnd), PCWSTR(q_wide.as_ptr()),
                            PCWSTR(title.as_ptr()), MB_YESNO | MB_ICONQUESTION,
                        );
                        let _ = tx.send(result.0 == 6); // IDYES = 6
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
                let w = GetSystemMetrics(SM_CXSCREEN);
                let h = GetSystemMetrics(SM_CYSCREEN);
                update_layered(hwnd, w, h);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_BUBBLE {
                SAY_TEXT.with(|s| *s.borrow_mut() = None);
                let _ = KillTimer(Some(hwnd), TIMER_BUBBLE);
                let w = GetSystemMetrics(SM_CXSCREEN);
                let h = GetSystemMetrics(SM_CYSCREEN);
                update_layered(hwnd, w, h);
            }
            LRESULT(0)
        }
        WM_DESTROY => { PostQuitMessage(0); LRESULT(0) }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ─── Layered window rendering ─────────────────────────────────────────────────
//
// We build a 32-bit ARGB DIB, draw into it with pixel-level functions, then
// call UpdateLayeredWindow with AC_SRC_ALPHA for per-pixel transparency.
//
// GDI functions leave the alpha byte at 0, so we write pixels directly.
// Pre-multiplied alpha is required: R, G, B = actual * alpha / 255.

/// Compose and push the overlay surface to the compositor.
fn update_layered(hwnd: HWND, screen_w: i32, screen_h: i32) {
    if screen_w <= 0 || screen_h <= 0 {
        return;
    }
    let w = screen_w as usize;
    let h = screen_h as usize;

    // Allocate pixel buffer (BGRA, pre-multiplied alpha, initially transparent)
    let mut pixels: Vec<u32> = vec![0u32; w * h];

    // ── Companion dot: 48×48, bottom-right, 16 px margin ─────────────────────
    let is_active = IS_ACTIVE.with(|a| *a.borrow());
    let dot_argb: u32 = if is_active {
        0xFF00CC00 // A=255, R=0,   G=204, B=0   → green
    } else {
        0xFF00CCFF // A=255, R=0,   G=204, B=255 → yellow (BGRA: 0xFF=A,0xFF=B,0xCC=G,0x00=R)
    };
    // Note: pixels are stored BGRA in memory but addressed as u32 ARGB on little-endian.
    // Windows DIBs are BGRA: byte[0]=B, byte[1]=G, byte[2]=R, byte[3]=A.
    // As u32 (little-endian): bits 0-7=B, 8-15=G, 16-23=R, 24-31=A.
    // We store: 0xAARRGGBB → needs to be swapped to 0xAaBbGgRr for BGRA.
    let (dr, dg, db, da) = argb_split(dot_argb);
    let dot_pixel = bgra_premul(db, dg, dr, da);
    fill_ellipse(&mut pixels, w, h,
        screen_w - 64, screen_h - 64, screen_w - 16, screen_h - 16,
        dot_pixel);

    // ── Status label area (white text, above dot) ─────────────────────────────
    let label = STATUS_LABEL.with(|l| l.borrow().clone());
    if !label.is_empty() {
        // Render text into the pixels via GDI + alpha correction
        let label_rect = Rect { x: screen_w - 320, y: screen_h - 80, w: 252, h: 12 };
        draw_text_pixels(&mut pixels, w, h, &label, label_rect, 0xFF_FF_FF_FF);
    }

    // ── Speech bubble ─────────────────────────────────────────────────────────
    let say_text = SAY_TEXT.with(|s| s.borrow().clone());
    if let Some(ref text) = say_text {
        // Semi-transparent dark background: #222222 at 87% opacity
        let (ba, br, bg, bb) = (220u32, 0x22u32, 0x22u32, 0x22u32);
        let bubble_pixel = bgra_premul(bb, bg, br, ba);
        fill_rounded_rect(&mut pixels, w, h,
            screen_w - 320, screen_h - 170, screen_w - 16, screen_h - 72,
            bubble_pixel, 12);

        let text_rect = Rect {
            x: screen_w - 310, y: screen_h - 162,
            w: 286, h: 82,
        };
        draw_text_pixels(&mut pixels, w, h, text, text_rect, 0xFF_FF_FF_FF);
    }

    push_to_compositor(hwnd, screen_w, screen_h, &pixels);
}

fn push_to_compositor(hwnd: HWND, w: i32, h: i32, pixels: &[u32]) {
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0u32, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(
            Some(mem_dc), &info, DIB_RGB_COLORS,
            &mut bits_ptr, None, 0,
        );
        let bitmap = match bitmap {
            Ok(b) if !b.0.is_null() => b,
            _ => { DeleteDC(mem_dc); ReleaseDC(None, screen_dc); return; }
        };
        let old = SelectObject(mem_dc, HGDIOBJ(bitmap.0));

        // Copy our ARGB pixels into the DIB (DIB is BGRA, our u32 pixel layout matches on LE)
        let dst = std::slice::from_raw_parts_mut(bits_ptr as *mut u32, (w * h) as usize);
        dst.copy_from_slice(pixels);

        let blend = BLENDFUNCTION {
            BlendOp: 0,       // AC_SRC_OVER
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1,   // AC_SRC_ALPHA (per-pixel alpha)
        };
        let pt_src = POINT { x: 0, y: 0 };
        let pt_dst = POINT { x: 0, y: 0 };
        let sz = SIZE { cx: w, cy: h };
        let _ = UpdateLayeredWindow(
            hwnd, Some(screen_dc), Some(&pt_dst), Some(&sz),
            Some(mem_dc), Some(&pt_src), windows::Win32::Foundation::COLORREF(0),
            Some(&blend), ULW_ALPHA,
        );

        SelectObject(mem_dc, old);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
    }
}

// ─── Pixel drawing primitives ─────────────────────────────────────────────────

struct Rect { x: i32, y: i32, w: i32, h: i32 }

/// Pre-multiply alpha: return u32 BGRA with pre-multiplied RGB.
fn bgra_premul(b: u32, g: u32, r: u32, a: u32) -> u32 {
    let pb = b * a / 255;
    let pg = g * a / 255;
    let pr = r * a / 255;
    (a << 24) | (pr << 16) | (pg << 8) | pb
}

fn argb_split(argb: u32) -> (u32, u32, u32, u32) {
    let a = (argb >> 24) & 0xFF;
    let r = (argb >> 16) & 0xFF;
    let g = (argb >> 8) & 0xFF;
    let b = argb & 0xFF;
    (a, r, g, b)
}

fn set_pixel(pixels: &mut [u32], w: usize, h: usize, x: i32, y: i32, pixel: u32) {
    if x < 0 || y < 0 || x as usize >= w || y as usize >= h { return; }
    pixels[y as usize * w + x as usize] = pixel;
}

fn fill_ellipse(pixels: &mut [u32], w: usize, h: usize,
                x1: i32, y1: i32, x2: i32, y2: i32, pixel: u32) {
    let cx = (x1 + x2) as f32 / 2.0;
    let cy = (y1 + y2) as f32 / 2.0;
    let rx = (x2 - x1) as f32 / 2.0;
    let ry = (y2 - y1) as f32 / 2.0;
    if rx <= 0.0 || ry <= 0.0 { return; }
    for py in y1..=y2 {
        for px in x1..=x2 {
            let dx = (px as f32 - cx) / rx;
            let dy = (py as f32 - cy) / ry;
            if dx * dx + dy * dy <= 1.0 {
                set_pixel(pixels, w, h, px, py, pixel);
            }
        }
    }
}

fn fill_rounded_rect(pixels: &mut [u32], w: usize, h: usize,
                     x1: i32, y1: i32, x2: i32, y2: i32,
                     pixel: u32, radius: i32) {
    for py in y1..=y2 {
        for px in x1..=x2 {
            // Check corners
            let in_rect = px >= x1 && px <= x2 && py >= y1 && py <= y2;
            if !in_rect { continue; }
            // Corner check: is this pixel inside the rounded corner?
            let near_left   = px < x1 + radius;
            let near_right  = px > x2 - radius;
            let near_top    = py < y1 + radius;
            let near_bottom = py > y2 - radius;
            let in_corner =
                (near_left && near_top) ||
                (near_right && near_top) ||
                (near_left && near_bottom) ||
                (near_right && near_bottom);
            if in_corner {
                // Find the nearest corner centre
                let cx = if near_left { x1 + radius } else { x2 - radius };
                let cy = if near_top  { y1 + radius } else { y2 - radius };
                let dx = px - cx; let dy = py - cy;
                if dx * dx + dy * dy > radius * radius { continue; }
            }
            set_pixel(pixels, w, h, px, py, pixel);
        }
    }
}

/// Draw text into the pixel buffer using GDI into a temp DC, then alpha-correct.
fn draw_text_pixels(pixels: &mut [u32], pw: usize, ph: usize,
                    text: &str, rect: Rect, _color_argb: u32) {
    if rect.w <= 0 || rect.h <= 0 { return; }
    let tw = rect.w as usize;
    let th = rect.h as usize;

    // Create a temp 32-bit DIB to draw text into
    let mut tmp = vec![0u32; tw * th];
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: rect.w, biHeight: -rect.h,
                biPlanes: 1, biBitCount: 32,
                biCompression: 0u32, // BI_RGB
                ..Default::default()
            }, ..Default::default()
        };
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(mem_dc), &info, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
            DeleteDC(mem_dc); ReleaseDC(None, screen_dc); return;
        };
        let old = SelectObject(mem_dc, HGDIOBJ(bmp.0));

        // Draw white text on black background (black = transparent key)
        use windows::Win32::Graphics::Gdi::{SetBkColor, SetTextColor, DrawTextW, BACKGROUND_MODE, SetBkMode, DT_WORDBREAK, DT_SINGLELINE, DT_VCENTER, DT_CENTER};
        use windows::Win32::Foundation::{COLORREF, RECT};
        SetBkColor(mem_dc, COLORREF(0x00000000)); // black = will stay transparent
        SetTextColor(mem_dc, COLORREF(0x00FFFFFF)); // white text
        SetBkMode(mem_dc, BACKGROUND_MODE(1)); // TRANSPARENT

        let mut tw_vec: Vec<u16> = text.encode_utf16().collect();
        let mut r = RECT { left: 0, top: 0, right: rect.w, bottom: rect.h };
        DrawTextW(mem_dc, &mut tw_vec, &mut r, DT_WORDBREAK);

        // Read back pixels
        let dib_pixels = std::slice::from_raw_parts(bits_ptr as *const u32, tw * th);
        tmp.copy_from_slice(dib_pixels);

        SelectObject(mem_dc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
    }

    // Composite: for each non-black pixel in temp, write it as fully-opaque white
    for (i, &px) in tmp.iter().enumerate() {
        if px & 0x00FFFFFF != 0 {
            let ty = (i / tw) as i32 + rect.y;
            let tx = (i % tw) as i32 + rect.x;
            if ty >= 0 && ty < ph as i32 && tx >= 0 && tx < pw as i32 {
                // Fully opaque white (pre-multiplied: same as non-premul for alpha=255)
                pixels[ty as usize * pw + tx as usize] = 0xFF_FF_FF_FF;
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().collect()
}
