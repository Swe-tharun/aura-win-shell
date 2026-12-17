//! MCP (Model Context Protocol) stdio server.
//!
//! Exposes desktop tools over JSON-RPC 2.0 on stdin/stdout so that Claude or
//! any other MCP client can drive the desktop directly — without the Python
//! brain. Run with: `win-shell.exe mcp`
//!
//! Tools:
//!   screenshot   – take a JPEG screenshot and return it as base64
//!   click        – click at (x, y)
//!   double_click – double-click at (x, y)
//!   type_text    – type a string
//!   press_key    – press a key combination (e.g. "ctrl+c")
//!   scroll       – scroll at (x, y) by (dx, dy) ticks
//!   get_cursor   – return current cursor position

use std::io::{BufRead, Write};

use serde_json::{json, Value};
use tracing::{debug, warn};

pub fn serve() {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) if !l.trim().is_empty() => l,
            Ok(_) => continue,
            Err(e) => {
                warn!("mcp: stdin read error: {e}");
                break;
            }
        };

        debug!("mcp ← {line}");

        let request: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let err = error_response(Value::Null, -32700, &format!("parse error: {e}"), None);
                write_response(&mut stdout, &err);
                continue;
            }
        };

        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request["method"].as_str().unwrap_or("");
        let params = request.get("params").cloned().unwrap_or(Value::Null);

        let response = dispatch(id, method, &params);
        write_response(&mut stdout, &response);
    }
}

fn dispatch(id: Value, method: &str, params: &Value) -> Value {
    match method {
        "initialize" => ok_response(id, json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "win-shell", "version": env!("CARGO_PKG_VERSION") }
        })),

        "notifications/initialized" => Value::Null, // no reply needed

        "ping" => ok_response(id, json!({})),

        "tools/list" => ok_response(id, json!({ "tools": TOOLS_SCHEMA.clone() })),

        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = &params["arguments"];
            call_tool(id, name, args)
        }

        other => error_response(id, -32601, &format!("method not found: {other}"), None),
    }
}

fn call_tool(id: Value, name: &str, args: &Value) -> Value {
    match name {
        "screenshot" => {
            match take_screenshot() {
                Ok(b64) => ok_response(id, json!({
                    "content": [{"type": "image", "data": b64, "mimeType": "image/jpeg"}]
                })),
                Err(e) => tool_error(id, &e),
            }
        }

        "click" | "double_click" => {
            let clicks = if name == "double_click" { 2 } else { 1 };
            let x = args["x"].as_f64().unwrap_or(0.0);
            let y = args["y"].as_f64().unwrap_or(0.0);
            let button = args["button"].as_str().unwrap_or("left");
            let line = format!("{x} {y} {button}");
            match crate::act::execute_mcp_click(&line, clicks) {
                Ok(()) => ok_response(id, json!({"content":[{"type":"text","text":"ok"}]})),
                Err(e) => tool_error(id, &e),
            }
        }

        "type_text" => {
            let text = args["text"].as_str().unwrap_or("");
            match crate::act::execute_mcp_type(text) {
                Ok(()) => ok_response(id, json!({"content":[{"type":"text","text":"ok"}]})),
                Err(e) => tool_error(id, &e),
            }
        }

        "press_key" => {
            let combo = args["keys"].as_str().unwrap_or("");
            match crate::act::execute_mcp_press(combo) {
                Ok(()) => ok_response(id, json!({"content":[{"type":"text","text":"ok"}]})),
                Err(e) => tool_error(id, &e),
            }
        }

        "scroll" => {
            let x = args["x"].as_f64().unwrap_or(0.0);
            let y = args["y"].as_f64().unwrap_or(0.0);
            let dx = args["dx"].as_i64().unwrap_or(0) as i32;
            let dy = args["dy"].as_i64().unwrap_or(0) as i32;
            let line = format!("{x} {y} {dx} {dy}");
            match crate::act::execute_mcp_scroll(&line) {
                Ok(()) => ok_response(id, json!({"content":[{"type":"text","text":"ok"}]})),
                Err(e) => tool_error(id, &e),
            }
        }

        "get_cursor" => {
            let (x, y) = crate::act::cursor_pos_logical();
            ok_response(id, json!({"content":[{"type":"text","text":format!("{x} {y}")}]}))
        }

        other => tool_error(id, &format!("unknown tool: {other}")),
    }
}

// ─── Screenshot ───────────────────────────────────────────────────────────────

fn take_screenshot() -> Result<String, String> {
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
        GetDC, ReleaseDC, SelectObject, SRCCOPY,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics;
    use windows::Win32::UI::WindowsAndMessaging::{SM_CXSCREEN, SM_CYSCREEN};

    let (width, height) = unsafe {
        (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
    };
    if width <= 0 || height <= 0 {
        return Err("GetSystemMetrics failed".into());
    }

    let (w, h) = (width as u32, height as u32);

    let bgra = unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
        let old = SelectObject(mem_dc, windows::Win32::Graphics::Gdi::HGDIOBJ(bitmap.0));

        BitBlt(mem_dc, 0, 0, width, height, Some(screen_dc), 0, 0, SRCCOPY);

        // Read pixels via BITMAPINFO / GetDIBits
        use windows::Win32::Graphics::Gdi::{GetDIBits, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS};
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0u32, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        GetDIBits(mem_dc, bitmap, 0, h, Some(buf.as_mut_ptr().cast()), std::ptr::addr_of!(info) as *mut _, DIB_RGB_COLORS);

        SelectObject(mem_dc, old);
        let _ = DeleteObject(windows::Win32::Graphics::Gdi::HGDIOBJ(bitmap.0));
        DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        buf
    };

    // Convert BGRA → RGB for JPEG encoding
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for chunk in bgra.chunks(4) {
        rgb.push(chunk[2]); // R
        rgb.push(chunk[1]); // G
        rgb.push(chunk[0]); // B
    }

    let mut jpeg = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80);
    enc.encode(&rgb, w, h, image::ColorType::Rgb8.into())
        .map_err(|e| format!("jpeg encode: {e}"))?;

    Ok(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &jpeg))
}

// ─── JSON-RPC helpers ─────────────────────────────────────────────────────────

fn ok_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i32, message: &str, data: Option<Value>) -> Value {
    let mut err = json!({ "code": code, "message": message });
    if let Some(d) = data {
        err["data"] = d;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": err })
}

fn tool_error(id: Value, msg: &str) -> Value {
    ok_response(id, json!({
        "content": [{"type": "text", "text": msg}],
        "isError": true
    }))
}

fn write_response(stdout: &mut impl Write, response: &Value) {
    if response.is_null() {
        return;
    }
    let s = serde_json::to_string(response).unwrap_or_default();
    debug!("mcp → {s}");
    let _ = writeln!(stdout, "{s}");
    let _ = stdout.flush();
}

// ─── Tool schema ─────────────────────────────────────────────────────────────

static TOOLS_SCHEMA: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| json!([
    {
        "name": "screenshot",
        "description": "Take a JPEG screenshot of the primary monitor and return it as base64.",
        "inputSchema": { "type": "object", "properties": {} }
    },
    {
        "name": "click",
        "description": "Click the mouse at screen coordinates (x, y).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "x": { "type": "number", "description": "X coordinate in physical pixels." },
                "y": { "type": "number", "description": "Y coordinate in physical pixels." },
                "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" }
            },
            "required": ["x", "y"]
        }
    },
    {
        "name": "double_click",
        "description": "Double-click at (x, y).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "x": { "type": "number" },
                "y": { "type": "number" }
            },
            "required": ["x", "y"]
        }
    },
    {
        "name": "type_text",
        "description": "Type a string of text at the current focus.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "Text to type." }
            },
            "required": ["text"]
        }
    },
    {
        "name": "press_key",
        "description": "Press a key combination, e.g. ctrl+c, alt+f4, escape.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "keys": { "type": "string", "description": "Key combo, e.g. 'ctrl+c' or 'shift+tab'." }
            },
            "required": ["keys"]
        }
    },
    {
        "name": "scroll",
        "description": "Scroll at (x, y) by (dx, dy) ticks.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "x": { "type": "number" },
                "y": { "type": "number" },
                "dx": { "type": "integer", "default": 0 },
                "dy": { "type": "integer", "default": 0 }
            },
            "required": ["x", "y"]
        }
    },
    {
        "name": "get_cursor",
        "description": "Return the current cursor position as 'x y'.",
        "inputSchema": { "type": "object", "properties": {} }
    }
]));
