/// Brain command executor — translates `computer.commands` lines into Win32 SendInput calls.
///
/// Wire protocol (from dispatch.py / session.py):
///   brain → client: {"type":"computer.commands","data":{"cmds":[{cmd_id,line,seq,mode,...}]}}
///   client → brain: {"type":"computer.command.results","data":{"results":[{cmd_id,ok,at}]}}
///
/// Security: OUR_TAG (0x05C7D1FE) is placed in dwExtraInfo for every SendInput call so the
/// brain's low-level hook can distinguish agent input from real user input.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tracing::{info, warn};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::ws_client::WsMessage;

/// Every SendInput call we make sets this in dwExtraInfo so the brain's hook can filter us out.
const OUR_TAG: usize = 0x05C7D1FE;

/// 15 ms between characters in Drive mode (matches TYPE_GAP_MS in the spec / dispatch.py comment).
const TYPE_GAP: Duration = Duration::from_millis(15);

/// Dispatch a full `computer.commands` data payload (the `cmds` array value) and reply.
pub async fn handle_commands(cmds: serde_json::Value, tx: mpsc::Sender<WsMessage>) {
    let Some(cmds) = cmds.as_array() else {
        warn!("computer.commands: cmds is not an array");
        return;
    };

    for cmd_val in cmds {
        let cmd_id = match cmd_val["cmd_id"].as_str() {
            Some(id) => id.to_string(),
            None => {
                warn!("computer.commands: missing cmd_id");
                continue;
            }
        };
        let line = match cmd_val["line"].as_str() {
            Some(l) => l.to_string(),
            None => {
                warn!("computer.commands: missing line for {cmd_id}");
                continue;
            }
        };
        let mode = cmd_val["mode"].as_str().unwrap_or("dry-run").to_string();

        info!(cmd_id = %cmd_id, mode = %mode, line = %line, "executing command");

        let (ok, error) = execute_line(line, mode).await;

        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();

        let mut result = serde_json::json!({
            "cmd_id": cmd_id,
            "ok": ok,
            "at": at,
        });
        if let Some(ref err) = error {
            result["error"] = serde_json::Value::String(err.clone());
            warn!(cmd_id = %result["cmd_id"], error = %err, "command failed");
        }

        let response = serde_json::json!({
            "type": "computer.command.results",
            "data": {"results": [result]}
        });

        if tx.send(WsMessage::Text(response.to_string())).await.is_err() {
            warn!("outbound channel closed; dropping command result");
        }
    }
}

/// Execute one command line asynchronously.  Dry-run mode returns ok without touching input.
async fn execute_line(line: String, mode: String) -> (bool, Option<String>) {
    if mode == "dry-run" {
        info!(mode = "dry-run", line = %line, "would execute");
        return (true, None);
    }
    tokio::task::spawn_blocking(move || execute_line_sync(&line))
        .await
        .unwrap_or_else(|e| (false, Some(format!("spawn_blocking panic: {e}"))))
}

fn execute_line_sync(line: &str) -> (bool, Option<String>) {
    let mut parts = line.splitn(2, ' ');
    let verb = parts.next().unwrap_or("").to_lowercase();
    let rest = parts.next().unwrap_or("").trim();

    match verb.as_str() {
        "click" => cmd_click(rest, 1),
        "double" => cmd_click(rest, 2),
        "type" => cmd_type(rest),
        "press" => cmd_press(rest),
        "scroll" => cmd_scroll(rest),
        "drag" => cmd_drag(rest),
        "move" => cmd_move(rest),
        "release" => cmd_release(rest),
        "focus" => match rest.trim().parse::<usize>() {
            Ok(n) if n > 0 => match focus_element(n) {
                Ok(()) => (true, None),
                Err(e) => (false, Some(e)),
            },
            _ => (false, Some("focus needs a positive integer".into())),
        },
        // Informational verbs — handled by overlay / brain, nothing to do here
        "done" | "say" | "note" | "task" | "inspect" => (true, None),
        other => {
            warn!("unknown command verb: {other}");
            (false, Some(format!("unknown_verb:{other}")))
        }
    }
}

// ─── individual command handlers ──────────────────────────────────────────────

fn cmd_click(args: &str, clicks: u32) -> (bool, Option<String>) {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        return err("click needs X Y");
    }
    let (x, y) = match parse_xy(parts[0], parts[1]) {
        Ok(v) => v,
        Err(e) => return err(&e),
    };
    let button = parts.get(2).copied().unwrap_or("left");

    if let Err(e) = send_mouse_move(x, y) {
        return err(&format!("move: {e}"));
    }
    std::thread::sleep(Duration::from_millis(10));
    for _ in 0..clicks {
        if let Err(e) = send_mouse_click(button) {
            return err(&format!("click: {e}"));
        }
        if clicks > 1 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    (true, None)
}

fn cmd_type(args: &str) -> (bool, Option<String>) {
    let text = match extract_quoted(args) {
        Some(t) => t,
        None => return err("type: missing quoted text"),
    };

    for ch in text.chars() {
        let inputs = char_inputs(ch);
        if inputs.is_empty() {
            continue;
        }
        if let Err(e) = dispatch_input(&inputs) {
            return err(&format!("type char {:?}: {e}", ch));
        }
        std::thread::sleep(TYPE_GAP);
    }
    (true, None)
}

fn cmd_press(args: &str) -> (bool, Option<String>) {
    // args = "ctrl+t" or "shift+ctrl+a" or "escape"
    let keys: Vec<&str> = args.split('+').map(str::trim).collect();
    let mut vks: Vec<u32> = Vec::new();
    for key in &keys {
        match vk_for_name(key) {
            Some(vk) => vks.push(vk),
            None => return err(&format!("unknown key: {key}")),
        }
    }

    // Key-down in order, key-up in reverse (matches macOS/Windows convention)
    let mut inputs: Vec<INPUT> = Vec::new();
    for &vk in &vks {
        inputs.push(key_input(vk, false));
    }
    for &vk in vks.iter().rev() {
        inputs.push(key_input(vk, true));
    }
    if let Err(e) = dispatch_input(&inputs) {
        return err(&format!("press: {e}"));
    }
    (true, None)
}

fn cmd_scroll(args: &str) -> (bool, Option<String>) {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 4 {
        return err("scroll needs X Y DX DY");
    }
    let (x, y) = match parse_xy(parts[0], parts[1]) {
        Ok(v) => v,
        Err(e) => return err(&e),
    };
    let dx: i32 = parts[2].parse().unwrap_or(0);
    let dy: i32 = parts[3].parse().unwrap_or(0);

    if let Err(e) = send_mouse_move(x, y) {
        return err(&format!("scroll move: {e}"));
    }
    std::thread::sleep(Duration::from_millis(10));
    // Vertical scroll: positive dy = scroll up = positive WHEEL_DELTA
    if dy != 0 {
        if let Err(e) = send_wheel(dy * 120, false) {
            return err(&format!("scroll v: {e}"));
        }
    }
    // Horizontal scroll
    if dx != 0 {
        if let Err(e) = send_wheel(dx * 120, true) {
            return err(&format!("scroll h: {e}"));
        }
    }
    (true, None)
}

fn cmd_drag(args: &str) -> (bool, Option<String>) {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 4 {
        return err("drag needs X1 Y1 X2 Y2");
    }
    let (x1, y1) = match parse_xy(parts[0], parts[1]) {
        Ok(v) => v,
        Err(e) => return err(&e),
    };
    let (x2, y2) = match parse_xy(parts[2], parts[3]) {
        Ok(v) => v,
        Err(e) => return err(&e),
    };

    let (ax1, ay1) = absolute_coords(x1, y1);
    let (ax2, ay2) = absolute_coords(x2, y2);

    let move1 = mouse_input_abs(ax1, ay1, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
    let down = mouse_input_abs(ax1, ay1, MOUSEEVENTF_LEFTDOWN);
    let move2 = mouse_input_abs(ax2, ay2, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
    let up = mouse_input_abs(ax2, ay2, MOUSEEVENTF_LEFTUP);

    let inputs = [move1, down];
    if let Err(e) = dispatch_input(&inputs) {
        return err(&format!("drag down: {e}"));
    }
    std::thread::sleep(Duration::from_millis(50));
    let inputs = [move2, up];
    if let Err(e) = dispatch_input(&inputs) {
        return err(&format!("drag up: {e}"));
    }
    (true, None)
}

fn cmd_move(args: &str) -> (bool, Option<String>) {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        return err("move needs X Y");
    }
    let (x, y) = match parse_xy(parts[0], parts[1]) {
        Ok(v) => v,
        Err(e) => return err(&e),
    };
    if let Err(e) = send_mouse_move(x, y) {
        return err(&format!("move: {e}"));
    }
    (true, None)
}

fn cmd_release(args: &str) -> (bool, Option<String>) {
    let button = args.trim();
    let flag = match button {
        "mouse" | "left" | "" => MOUSEEVENTF_LEFTUP,
        "right" => MOUSEEVENTF_RIGHTUP,
        "middle" => MOUSEEVENTF_MIDDLEUP,
        _ => return err(&format!("release: unknown button {button}")),
    };
    let pos = cursor_pos();
    let input = mouse_input_abs(pos.0, pos.1, flag);
    if let Err(e) = dispatch_input(&[input]) {
        return err(&format!("release: {e}"));
    }
    (true, None)
}

// ─── SendInput helpers ────────────────────────────────────────────────────────

fn send_mouse_move(x: f64, y: f64) -> Result<(), String> {
    let (ax, ay) = absolute_coords(x, y);
    let input = mouse_input_abs(ax, ay, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
    dispatch_input(&[input])
}

fn send_mouse_click(button: &str) -> Result<(), String> {
    let pos = cursor_pos();
    let (down_flag, up_flag) = match button {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    };
    let inputs = [
        mouse_input_abs(pos.0, pos.1, down_flag),
        mouse_input_abs(pos.0, pos.1, up_flag),
    ];
    dispatch_input(&inputs)
}

fn send_wheel(delta: i32, horizontal: bool) -> Result<(), String> {
    let pos = cursor_pos();
    let flag = if horizontal {
        // MOUSEEVENTF_HWHEEL = 0x1000
        windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS(0x1000)
    } else {
        MOUSEEVENTF_WHEEL
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: pos.0,
                dy: pos.1,
                mouseData: delta as u32,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: OUR_TAG,
            },
        },
    };
    dispatch_input(&[input])
}

fn mouse_input_abs(dx: i32, dy: i32, flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OUR_TAG,
            },
        },
    }
}

fn key_input(vk: u32, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) } as u16;
    let extended = EXTENDED_VKS.contains(&vk);
    let mut flags = if up { KEYEVENTF_KEYUP } else { windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(0) };
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk as u16),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OUR_TAG,
            },
        },
    }
}

fn unicode_input(unit: u16, up: bool) -> INPUT {
    let flags = KEYEVENTF_UNICODE | if up { KEYEVENTF_KEYUP } else { windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(0) };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OUR_TAG,
            },
        },
    }
}

fn char_inputs(ch: char) -> Vec<INPUT> {
    // Special chars that need VK codes instead of unicode events
    let vk_opt = match ch {
        '\n' | '\r' => Some(0x0D_u32), // VK_RETURN
        '\t' => Some(0x09_u32),        // VK_TAB
        _ => None,
    };
    if let Some(vk) = vk_opt {
        return vec![key_input(vk, false), key_input(vk, true)];
    }

    // All other chars: UTF-16 surrogate pairs handled naturally
    let mut buf = [0u16; 2];
    let units = ch.encode_utf16(&mut buf);
    let mut inputs = Vec::new();
    for &unit in units.iter() {
        inputs.push(unicode_input(unit, false));
        inputs.push(unicode_input(unit, true));
    }
    inputs
}

fn dispatch_input(inputs: &[INPUT]) -> Result<(), String> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        Err(format!(
            "SendInput: sent {sent}/{} — target may be elevated (UIPI)",
            inputs.len()
        ))
    } else {
        Ok(())
    }
}

// ─── coordinate helpers ───────────────────────────────────────────────────────

/// Convert logical screen coordinates to virtual-desktop absolute (0..=65535 per axis).
/// Formula from act/windows.py: (value - origin) * 65535 / (span - 1).
fn absolute_coords(x: f64, y: f64) -> (i32, i32) {
    let (left, top, width, height) = virtual_screen();
    let ax = normalize_axis(x, left as f64, width as f64);
    let ay = normalize_axis(y, top as f64, height as f64);
    (ax, ay)
}

fn normalize_axis(value: f64, origin: f64, span: f64) -> i32 {
    if span <= 1.0 {
        return 0;
    }
    let scaled = ((value - origin) * 65535.0 / (span - 1.0)).round() as i32;
    scaled.clamp(0, 65535)
}

fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

fn cursor_pos() -> (i32, i32) {
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
    }
    // Return absolute (virtual-desktop normalised) form for use in mouse events
    absolute_coords(pt.x as f64, pt.y as f64)
}

// ─── parsing helpers ──────────────────────────────────────────────────────────

fn parse_xy(sx: &str, sy: &str) -> Result<(f64, f64), String> {
    let x: f64 = sx.parse().map_err(|_| format!("invalid x: {sx}"))?;
    let y: f64 = sy.parse().map_err(|_| format!("invalid y: {sy}"))?;
    Ok((x, y))
}

/// Extract the content of the first quoted string in `s`, handling \" and \\ escapes.
/// Falls back to the unquoted value if no quotes found.
fn extract_quoted(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if !s.starts_with('"') {
        return Some(s.to_string());
    }
    let mut result = String::new();
    let mut chars = s.chars();
    chars.next(); // skip opening "
    let mut escaped = false;
    for ch in chars {
        if escaped {
            match ch {
                '"' => result.push('"'),
                '\\' => result.push('\\'),
                'n' => result.push('\n'),
                't' => result.push('\t'),
                'r' => result.push('\r'),
                _ => {
                    result.push('\\');
                    result.push(ch);
                }
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            break;
        } else {
            result.push(ch);
        }
    }
    Some(result)
}

fn err(msg: &str) -> (bool, Option<String>) {
    (false, Some(msg.to_string()))
}

// ─── Public helpers for MCP server ───────────────────────────────────────────

pub fn execute_mcp_click(args: &str, clicks: u32) -> Result<(), String> {
    let (ok, e) = cmd_click(args, clicks);
    if ok { Ok(()) } else { Err(e.unwrap_or_default()) }
}

pub fn execute_mcp_type(text: &str) -> Result<(), String> {
    let quoted = format!("\"{}\"", text.replace('\\', r"\\").replace('"', r#"\""#));
    let (ok, e) = cmd_type(&quoted);
    if ok { Ok(()) } else { Err(e.unwrap_or_default()) }
}

pub fn execute_mcp_press(combo: &str) -> Result<(), String> {
    let (ok, e) = cmd_press(combo);
    if ok { Ok(()) } else { Err(e.unwrap_or_default()) }
}

pub fn execute_mcp_scroll(args: &str) -> Result<(), String> {
    let (ok, e) = cmd_scroll(args);
    if ok { Ok(()) } else { Err(e.unwrap_or_default()) }
}

/// Return cursor position in logical (physical) pixels.
pub fn cursor_pos_logical() -> (i32, i32) {
    let mut pt = POINT { x: 0, y: 0 };
    unsafe { let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt); }
    (pt.x, pt.y)
}

/// Focus the Nth keyboard-focusable UI element in the foreground window (1-based).
pub fn focus_element(n: usize) -> Result<(), String> {
    use windows::Win32::UI::Accessibility::{
        IUIAutomation, IUIAutomationCondition, TreeScope_Descendants,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    use windows::core::GUID;

    const CLSID_UI_AUTOMATION: GUID = GUID {
        data1: 0xff48dba4, data2: 0x60ef, data3: 0x4201,
        data4: [0xaa, 0x87, 0x54, 0x10, 0x3e, 0xef, 0x59, 0x4e],
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

        let automation: IUIAutomation =
            CoCreateInstance(&CLSID_UI_AUTOMATION, None, CLSCTX_ALL)
                .map_err(|e| format!("CoCreateInstance IUIAutomation: {e}"))?;

        let hwnd = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
        if hwnd.0.is_null() {
            return Err("no foreground window".into());
        }

        let root = automation
            .ElementFromHandle(hwnd)
            .map_err(|e| format!("ElementFromHandle: {e}"))?;

        let true_condition: IUIAutomationCondition = automation
            .CreateTrueCondition()
            .map_err(|e| format!("CreateTrueCondition: {e}"))?;

        let elements = root
            .FindAll(TreeScope_Descendants, &true_condition)
            .map_err(|e| format!("FindAll: {e}"))?;

        let count = elements.Length().map_err(|e| format!("Length: {e}"))?;
        let mut focusable_idx = 0usize;

        for i in 0..count {
            let element = elements.GetElement(i).map_err(|e| format!("GetElement({i}): {e}"))?;

            // Check IsKeyboardFocusable via direct property accessor
            let is_focusable = element.CurrentIsKeyboardFocusable()
                .map(|b| b.as_bool())
                .unwrap_or(false);

            if is_focusable {
                focusable_idx += 1;
                if focusable_idx == n {
                    element.SetFocus().map_err(|e| format!("SetFocus: {e}"))?;
                    return Ok(());
                }
            }
        }

        Err(format!("only {focusable_idx} focusable elements found (requested {n})"))
    }
}

// ─── VK name table ───────────────────────────────────────────────────────────
// Ported directly from freefall/src/freefall/act/windows.py VK_NAMES dict.

fn vk_for_name(name: &str) -> Option<u32> {
    let n = name.to_lowercase();
    // Single letters → VK = ASCII uppercase
    if n.len() == 1 {
        let ch = n.chars().next().unwrap();
        if ch.is_ascii_alphabetic() {
            return Some(ch.to_ascii_uppercase() as u32);
        }
        if ch.is_ascii_digit() {
            return Some(ch as u32);
        }
    }
    // Named keys
    let vk = match n.as_str() {
        "=" | "+" => 0xBB,
        "-" => 0xBD,
        "[" => 0xDB,
        "]" => 0xDD,
        "'" => 0xDE,
        ";" => 0xBA,
        "\\" => 0xDC,
        "," => 0xBC,
        "/" => 0xBF,
        "." => 0xBE,
        "`" => 0xC0,
        "return" | "enter" => 0x0D,
        "tab" => 0x09,
        "space" => 0x20,
        "delete" | "backspace" => 0x08,
        "escape" | "esc" => 0x1B,
        "forwarddelete" => 0x2E,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "help" | "insert" => 0x2D,
        "capslock" => 0x14,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        "volumeup" => 0xAF,
        "volumedown" => 0xAE,
        "mute" => 0xAD,
        "cmd" | "win" | "super" => 0x5B,          // VK_LWIN
        "rightcmd" | "rightwin" => 0x5C,            // VK_RWIN
        "shift" => 0xA0,                             // VK_LSHIFT
        "rightshift" => 0xA1,
        "control" | "ctrl" => 0xA2,                 // VK_LCONTROL
        "rightcontrol" | "rightctrl" => 0xA3,
        "option" | "alt" => 0xA4,                   // VK_LMENU
        "rightoption" | "rightalt" => 0xA5,
        "numpad0" => 0x60,
        "numpad1" => 0x61,
        "numpad2" => 0x62,
        "numpad3" => 0x63,
        "numpad4" => 0x64,
        "numpad5" => 0x65,
        "numpad6" => 0x66,
        "numpad7" => 0x67,
        "numpad8" => 0x68,
        "numpad9" => 0x69,
        _ => return None,
    };
    Some(vk)
}

/// VKs that need KEYEVENTF_EXTENDEDKEY (from act/windows.py EXTENDED_VKS).
const EXTENDED_VKS: &[u32] = &[
    0x2D, // VK_INSERT
    0x2E, // VK_DELETE
    0x24, // VK_HOME
    0x23, // VK_END
    0x21, // VK_PRIOR (PageUp)
    0x22, // VK_NEXT (PageDown)
    0x25, // VK_LEFT
    0x26, // VK_UP
    0x27, // VK_RIGHT
    0x28, // VK_DOWN
    0x90, // VK_NUMLOCK
    0x2C, // VK_SNAPSHOT (PrintScreen)
    0x91, // VK_SCROLL
    0x5B, // VK_LWIN
    0x5C, // VK_RWIN
    0xA3, // VK_RCONTROL
    0xA5, // VK_RMENU
];
