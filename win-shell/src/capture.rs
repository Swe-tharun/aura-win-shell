//! Windows.Graphics.Capture → JPEG frames → brain WebSocket.
//!
//! Architecture:
//!   A dedicated OS thread (not a tokio task) owns the D3D11 device and WGC
//!   session.  The FrameArrived callback runs on a WinRT threadpool thread and
//!   uses mpsc::Sender::blocking_send to push frames without blocking the
//!   tokio runtime.
//!
//! Key pitfalls:
//!   - WinRT must be initialised per-thread via RoInitialize before any WinRT call.
//!   - ID3D11DeviceContext is NOT thread-safe; we keep it exclusively on the
//!     FrameArrived callback thread (never touched from tokio tasks).
//!   - Staging-texture row pitch >= width*4 due to alignment; always copy row-by-row.
//!   - SetIsBorderRequired/SetIsCursorCaptureEnabled are Windows 11+; ignore errors.
//!   - CopyResource/Map take &ID3D11Resource; cast the texture explicitly.
//!   - Frame pool size must match the item's current size; TODO Day 3: recreate on resize.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use windows::core::BOOL;
use windows::core::Interface;
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::{HMODULE, LPARAM, POINT, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
                ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                IDXGIDevice,
            },
            Gdi::{
                EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
                MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY,
            },
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RO_INIT_MULTITHREADED, RoInitialize,
        },
        UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
    },
};

use crate::{
    protocol::{encode_frame_header, KIND_FRAME},
    ws_client::WsMessage,
};

const MAX_WIDTH: u32 = 1280;
const JPEG_QUALITY: u8 = 80;
const TARGET_FPS: u64 = 30;
const HEARTBEAT_S: u64 = 2;
const HASH_STEP: usize = 32; // sample every Nth pixel for change detection

/// Per-frame mutable state shared between the FrameArrived callback iterations.
/// A Mutex is used for interior mutability (the closure must be Fn, not FnMut).
struct FrameState {
    /// Cached staging texture (re-created when resolution changes).
    staging: Option<ID3D11Texture2D>,
    staging_w: u32,
    staging_h: u32,
    last_hash: u64,
    seq: u32,
    last_sent: Instant,
    last_heartbeat: Instant,
}

impl FrameState {
    fn new() -> Self {
        let now = Instant::now() - Duration::from_secs(1);
        Self {
            staging: None,
            staging_w: 0,
            staging_h: 0,
            last_hash: 0,
            seq: 0,
            last_sent: now,
            last_heartbeat: now,
        }
    }
}

/// Keeps WGC objects alive on the capture OS-thread.
struct WgcCapture {
    _frame_pool: Direct3D11CaptureFramePool,
    _session: GraphicsCaptureSession,
}

/// Return the number of connected monitors (minimum 1).
pub fn monitor_count() -> u32 {
    enumerate_monitors().len().max(1) as u32
}

/// Enumerate all connected monitors.  Falls back to the primary monitor if
/// EnumDisplayMonitors returns nothing (e.g. inside certain VMs / RDP sessions).
fn enumerate_monitors() -> Vec<isize> {
    let mut raw_handles: Vec<isize> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(monitor_enum_proc),
            LPARAM(&mut raw_handles as *mut Vec<isize> as isize),
        );
    }
    if raw_handles.is_empty() {
        // Fallback: primary monitor
        let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        raw_handles.push(hmon.0 as isize);
    }
    raw_handles
}

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let handles = &mut *(lparam.0 as *mut Vec<isize>);
    handles.push(hmonitor.0 as isize);
    BOOL(1) // return TRUE to continue enumeration
}

/// Physical monitor description used to populate `session.create`.
pub struct MonitorDesc {
    pub handle: isize,
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
}

/// Enumerate all monitors with physical bounds and effective DPI.
pub fn enumerate_monitor_descs() -> Vec<MonitorDesc> {
    let handles = enumerate_monitors();
    handles
        .into_iter()
        .enumerate()
        .map(|(idx, raw)| {
            let id = (idx + 1) as u32;
            let hmon = HMONITOR(raw as *mut _);
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            let (x, y, width, height) = unsafe {
                if GetMonitorInfoW(hmon, &mut info.monitorInfo).as_bool() {
                    let r = &info.monitorInfo.rcMonitor;
                    (r.left, r.top, (r.right - r.left) as u32, (r.bottom - r.top) as u32)
                } else {
                    (0, 0, 1920, 1080)
                }
            };
            let mut dpi_x: u32 = 0;
            let mut dpi_y: u32 = 0;
            let dpi = unsafe {
                if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() {
                    dpi_x
                } else {
                    96
                }
            };
            MonitorDesc { handle: raw, id, x, y, width, height, dpi }
        })
        .collect()
}

/// Spawn one WGC capture OS-thread per monitor.
///
/// Each thread sends frames tagged with its display ID (1-based).
/// The primary monitor (display 1) must start successfully; secondary displays
/// failing are logged as warnings but do not abort startup.
pub fn start(tx: mpsc::Sender<WsMessage>) -> Result<()> {
    let monitors = enumerate_monitor_descs();
    info!("display: found {} monitor(s)", monitors.len());

    for desc in monitors {
        let display_id = desc.id;
        let raw_handle = desc.handle;
        let is_primary = display_id == 1;
        let tx2 = tx.clone();

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Error>(0);

        std::thread::Builder::new()
            .name(format!("wgc-capture-{display_id}"))
            .spawn(move || {
                // Reconstruct HMONITOR inside the thread (raw pointer, not Send).
                let hmonitor = HMONITOR(raw_handle as *mut _);
                match setup_wgc(tx2, hmonitor, display_id) {
                    Err(e) => {
                        let _ = ready_tx.send(e);
                    }
                    Ok(wgc) => {
                        drop(ready_tx);
                        std::mem::forget(wgc);
                        loop {
                            std::thread::sleep(Duration::from_secs(3600));
                        }
                    }
                }
            })
            .with_context(|| format!("spawn wgc-capture-{display_id}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                info!("display {display_id}: WGC capture started");
            }
            Ok(e) if is_primary => return Err(e),
            Ok(e) => warn!("display {display_id}: capture failed (non-fatal): {e:#}"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if is_primary => {
                anyhow::bail!("capture thread setup timed out after 10 s")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                warn!("display {display_id}: setup timed out (non-fatal)");
            }
        }
    }

    Ok(())
}

fn setup_wgc(
    tx: mpsc::Sender<WsMessage>,
    hmonitor: HMONITOR,
    display_id: u32,
) -> Result<WgcCapture> {
    // Initialise WinRT for this OS thread (required before any WinRT API).
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.ok();

    // ── D3D11 device + immediate context ─────────────────────────────────────
    let mut raw_device: Option<ID3D11Device> = None;
    let mut raw_ctx: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut raw_device),
            None,
            Some(&mut raw_ctx),
        )
    }
    .context("D3D11CreateDevice")?;

    let device = raw_device.unwrap();
    let context = Arc::new(raw_ctx.unwrap());

    // ── IDirect3DDevice (WinRT wrapper over IDXGIDevice) ─────────────────────
    let dxgi: IDXGIDevice = device.cast().context("cast IDXGIDevice")?;
    let winrt_device: IDirect3DDevice = unsafe {
        CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
            .context("CreateDirect3D11DeviceFromDXGIDevice")?
            .cast()
            .context("cast IDirect3DDevice")?
    };

    // ── Capture item for the given monitor ───────────────────────────────────
    let interop: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("IGraphicsCaptureItemInterop factory")?;
    let item: GraphicsCaptureItem =
        unsafe { interop.CreateForMonitor(hmonitor) }.context("CreateForMonitor")?;

    let size = item.Size().context("item.Size")?;
    info!(
        display = display_id,
        width = size.Width,
        height = size.Height,
        "WGC capture item ready"
    );

    // ── Frame pool (2 buffers, BGRA8) ─────────────────────────────────────────
    let frame_pool = Direct3D11CaptureFramePool::Create(
        &winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        SizeInt32 { Width: size.Width, Height: size.Height },
    )
    .context("Direct3D11CaptureFramePool::Create")?;

    // ── Session ───────────────────────────────────────────────────────────────
    let session = frame_pool
        .CreateCaptureSession(&item)
        .context("CreateCaptureSession")?;

    // Win11-only options; ignore errors on Win10.
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(false);

    // ── FrameArrived callback ─────────────────────────────────────────────────
    let device_arc = Arc::new(device);
    let frame_state = Arc::new(Mutex::new(FrameState::new()));
    // Track pool size for resize detection; guarded by its own Mutex so the callback
    // can update it without holding the frame state lock.
    let pool_size = Arc::new(Mutex::new(size));

    let handler = {
        let tx = tx.clone();
        let device = device_arc.clone();
        let context = context.clone();
        let state = frame_state.clone();
        let pool_size = pool_size.clone();

        TypedEventHandler::<Direct3D11CaptureFramePool, _>::new(
            move |pool: windows::core::Ref<'_, Direct3D11CaptureFramePool>, _| {
                let Some(pool) = pool.as_ref() else { return Ok(()) };
                let Ok(frame) = pool.TryGetNextFrame() else { return Ok(()) };

                // ── Resize detection: skip frames while size is changing ──────────
                // IDirect3DDevice is not Send, so Recreate must happen on the thread
                // that owns the device. Here we simply drop mismatched frames; the
                // staging texture in process_frame is re-allocated per-frame already.
                if let Ok(content_size) = frame.ContentSize() {
                    let mut ps = pool_size.lock().unwrap();
                    if content_size.Width != ps.Width || content_size.Height != ps.Height {
                        info!(
                            display = display_id,
                            old_w = ps.Width, old_h = ps.Height,
                            new_w = content_size.Width, new_h = content_size.Height,
                            "display resolution changed; skipping frame"
                        );
                        *ps = content_size;
                        return Ok(());
                    }
                }

                if let Err(e) = process_frame(&frame, &device, &context, &tx, &state, display_id) {
                    warn!("frame error (display {display_id}): {e:#}");
                }
                Ok(())
            },
        )
    };

    frame_pool
        .FrameArrived(&handler)
        .context("FrameArrived subscribe")?;

    session.StartCapture().context("StartCapture")?;
    info!(display = display_id, "WGC capture started at ~{TARGET_FPS} fps");

    Ok(WgcCapture {
        _frame_pool: frame_pool,
        _session: session,
    })
}

fn process_frame(
    frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    tx: &mpsc::Sender<WsMessage>,
    state: &Arc<Mutex<FrameState>>,
    display_id: u32,
) -> Result<()> {
    let mut st = state.lock().unwrap();

    // ── FPS throttle ─────────────────────────────────────────────────────────
    let min_interval = Duration::from_millis(1000 / TARGET_FPS);
    if st.last_sent.elapsed() < min_interval {
        return Ok(());
    }

    // ── Get D3D11 texture from WGC surface ────────────────────────────────────
    let surface = frame.Surface().context("Surface")?;
    let access: IDirect3DDxgiInterfaceAccess =
        surface.cast().context("cast IDirect3DDxgiInterfaceAccess")?;
    let tex: ID3D11Texture2D =
        unsafe { access.GetInterface() }.context("GetInterface ID3D11Texture2D")?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    let (width, height) = (desc.Width, desc.Height);

    // ── Ensure staging texture matches current resolution ─────────────────────
    if st.staging.is_none() || st.staging_w != width || st.staging_h != height {
        let sdesc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&sdesc, None, Some(&mut staging)) }
            .context("CreateTexture2D staging")?;
        st.staging = staging;
        st.staging_w = width;
        st.staging_h = height;
        debug!(width, height, "new staging texture");
    }
    let staging = st.staging.as_ref().unwrap();

    // ── GPU copy: captured texture → CPU-readable staging ─────────────────────
    // CopyResource takes &ID3D11Resource; cast both textures.
    let src: ID3D11Resource = tex.cast().context("cast src ID3D11Resource")?;
    let dst: ID3D11Resource = staging.cast().context("cast dst ID3D11Resource")?;
    unsafe { context.CopyResource(&dst, &src) };

    // ── Map staging → read BGRA bytes ─────────────────────────────────────────
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .context("Map staging")?;

    let bgra: Vec<u8> = {
        let row_pitch = mapped.RowPitch as usize;
        let row_bytes = (width * 4) as usize;
        let mut data = Vec::with_capacity(row_bytes * height as usize);
        for y in 0..height as usize {
            let row_ptr = (mapped.pData as usize + y * row_pitch) as *const u8;
            let row = unsafe { std::slice::from_raw_parts(row_ptr, row_bytes) };
            data.extend_from_slice(row);
        }
        data
    };
    unsafe { context.Unmap(&dst, 0) };

    // ── Change detection ──────────────────────────────────────────────────────
    let hash = quick_hash(&bgra);
    let heartbeat_due = st.last_heartbeat.elapsed() >= Duration::from_secs(HEARTBEAT_S);
    if hash == st.last_hash && !heartbeat_due {
        return Ok(());
    }

    // ── Encode ────────────────────────────────────────────────────────────────
    let jpeg = encode_jpeg(&bgra, width, height).context("encode_jpeg")?;

    // ── Build binary message: 13-byte header + JPEG ───────────────────────────
    st.seq = st.seq.wrapping_add(1).max(1); // seq must be > 0
    let seq = st.seq;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();

    let header = encode_frame_header(KIND_FRAME, ts, seq);
    let mut binary = Vec::with_capacity(header.len() + jpeg.len());
    binary.extend_from_slice(&header);
    binary.extend_from_slice(&jpeg);

    // ── Send (non-blocking: drop frame if the channel is full) ────────────────
    if tx.try_send(WsMessage::Binary(binary)).is_ok() {
        // media.frame.meta so brain marks the frame meta_received = True
        let meta = format!(
            r#"{{"type":"media.frame.meta","data":{{"seq":{},"display":{}}}}}"#,
            seq, display_id
        );
        let _ = tx.try_send(WsMessage::Text(meta));

        st.last_hash = hash;
        st.last_sent = Instant::now();
        if heartbeat_due {
            st.last_heartbeat = Instant::now();
        }
        debug!(seq, display = display_id, "sent frame ({} B JPEG, {}x{})", jpeg.len(), width.min(MAX_WIDTH), height.min(MAX_WIDTH * height / width));
    }

    Ok(())
}

/// Fast change detection: hash every HASH_STEP-th BGRA pixel.
fn quick_hash(pixels: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    for i in (0..pixels.len()).step_by(HASH_STEP * 4) {
        // Safety: i is always a valid index.
        let end = (i + 4).min(pixels.len());
        pixels[i..end].hash(&mut h);
    }
    h.finish()
}

fn encode_jpeg(bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    // Convert BGRA → RGB (image crate uses RGB for JPEG).
    let rgb: Vec<u8> = bgra
        .chunks_exact(4)
        .flat_map(|b| [b[2], b[1], b[0]])
        .collect();

    let img =
        image::RgbImage::from_raw(width, height, rgb).context("RgbImage from raw BGRA")?;

    // Downscale to max MAX_WIDTH px wide, preserving aspect ratio.
    let img: image::RgbImage = if width > MAX_WIDTH {
        let new_h = (MAX_WIDTH as f64 * height as f64 / width as f64).round() as u32;
        image::imageops::resize(&img, MAX_WIDTH, new_h, image::imageops::FilterType::Triangle)
    } else {
        img
    };

    let mut buf = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, JPEG_QUALITY)
        .encode_image(&img)
        .context("JPEG encode")?;

    Ok(buf)
}
