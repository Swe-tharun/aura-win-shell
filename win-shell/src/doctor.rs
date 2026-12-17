//! Health check: `win-shell.exe doctor`
//! Verifies that all subsystems are ready before running.

use std::time::Duration;

use tracing::info;

use crate::config::Config;

#[derive(Debug)]
pub struct CheckResult {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

pub async fn run(cfg: &Config) {
    println!("win-shell doctor\n");

    let mut all_ok = true;
    for result in checks(cfg).await {
        let icon = if result.ok { "✓" } else { "✗" };
        println!("  {icon}  {}  —  {}", result.name, result.detail);
        if !result.ok {
            all_ok = false;
        }
    }

    println!();
    if all_ok {
        println!("All checks passed. Ready to run.");
    } else {
        println!("Some checks failed. See above for details.");
    }
}

async fn checks(cfg: &Config) -> Vec<CheckResult> {
    let mut out = Vec::new();

    // ── Displays ──────────────────────────────────────────────────────────────
    let monitors = crate::capture::enumerate_monitor_descs();
    out.push(CheckResult {
        name: "displays",
        ok: !monitors.is_empty(),
        detail: if monitors.is_empty() {
            "no monitors found".into()
        } else {
            monitors
                .iter()
                .map(|m| format!("display{}  {}×{}  @{}dpi", m.id, m.width, m.height, m.dpi))
                .collect::<Vec<_>>()
                .join(", ")
        },
    });

    // ── Windows Credential Manager ────────────────────────────────────────────
    let key_name = cfg
        .brain
        .api_key_name
        .as_deref()
        .unwrap_or("nvidia_api_key");
    let key_ok = matches!(crate::keystore::get(key_name), Ok(Some(_)));
    out.push(CheckResult {
        name: "credential manager",
        ok: key_ok,
        detail: if key_ok {
            format!("Freefall/{key_name} found")
        } else {
            format!("Freefall/{key_name} not found — run `win-shell.exe key set {key_name}`")
        },
    });

    // ── WASAPI audio ──────────────────────────────────────────────────────────
    let (audio_ok, audio_detail) = check_audio();
    out.push(CheckResult {
        name: "audio (WASAPI)",
        ok: audio_ok,
        detail: audio_detail,
    });

    // ── Brain connectivity ────────────────────────────────────────────────────
    let brain_url = cfg
        .brain
        .url
        .as_deref()
        .unwrap_or(crate::ws_client::DEFAULT_BRAIN_URL);
    let (brain_ok, brain_detail) = check_brain(brain_url).await;
    out.push(CheckResult {
        name: "brain",
        ok: brain_ok,
        detail: brain_detail,
    });

    out
}

fn check_audio() -> (bool, String) {
    use windows::Win32::Media::Audio::{
        IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eConsole,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_APARTMENTTHREADED};

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let enumerator: windows::core::Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL);
        match enumerator {
            Err(e) => (false, format!("CoCreateInstance IMMDeviceEnumerator: {e}")),
            Ok(enumerator) => {
                match enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) {
                    Err(e) => (false, format!("no default capture device: {e}")),
                    Ok(_) => (true, "default microphone capture device found".into()),
                }
            }
        }
    }
}

async fn check_brain(url: &str) -> (bool, String) {
    use tokio_tungstenite::connect_async;
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        connect_async(url),
    )
    .await;

    match result {
        Ok(Ok(_)) => (true, format!("{url} — connected")),
        Ok(Err(e)) => (false, format!("{url} — {e}")),
        Err(_) => (false, format!("{url} — timed out after 3 s (brain not running?)")),
    }
}
