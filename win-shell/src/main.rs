//! win-shell: Windows host process for the Freefall brain.
//!
//! Usage:
//!   win-shell.exe              # connect to already-running brain
//!   win-shell.exe --spawn      # start brain, then connect
//!   win-shell.exe key set [<name>]     # store API key in Credential Manager
//!   win-shell.exe key delete [<name>]  # remove key

mod act;
mod audio;
mod capture;
mod config;
mod doctor;
mod hotkey;
mod interrupt;
mod keystore;
mod mcp;
mod overlay;
mod protocol;
mod tray;
mod ws_client;

use std::time::Duration;

use anyhow::{Context, Result};
use tracing::{error, info, warn};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use ws_client::{send_json, WsHandle};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let sub = args.get(1).map(|s| s.as_str());

    // Subcommands that don't need a full runtime
    if sub == Some("key") {
        return key_cmd(&args);
    }
    if sub == Some("mcp") {
        // MCP stdio server: suppress all log output (would corrupt JSON-RPC)
        mcp::serve();
        return Ok(());
    }
    if sub == Some("doctor") {
        // Health check: needs a minimal runtime for async brain connectivity check
        let cfg = config::load();
        tokio::runtime::Runtime::new()?.block_on(doctor::run(&cfg));
        return Ok(());
    }

    run_shell()
}

fn key_cmd(args: &[String]) -> Result<()> {
    match args.get(2).map(|s| s.as_str()) {
        Some("set") => {
            let name = args.get(3).map(|s| s.as_str()).unwrap_or("nvidia_api_key");
            let secret = rpassword::prompt_password(format!("Value for {name} (hidden): "))
                .context("failed to read secret")?;
            if secret.is_empty() {
                anyhow::bail!("empty value — key not stored");
            }
            keystore::set(name, &secret)?;
            println!("stored: Freefall/{name}");
        }
        Some("delete") => {
            let name = args.get(3).map(|s| s.as_str()).unwrap_or("nvidia_api_key");
            keystore::delete(name)?;
            println!("deleted: Freefall/{name}");
        }
        _ => {
            eprintln!("Usage:");
            eprintln!("  win-shell.exe key set [<name>]     store a key in Credential Manager");
            eprintln!("  win-shell.exe key delete [<name>]  remove a key");
            eprintln!("  (default <name> = nvidia_api_key)");
        }
    }
    Ok(())
}

#[tokio::main]
async fn run_shell() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4; mirrors _win32.py ensure_dpi_aware().
    unsafe {
        if let Err(e) = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) {
            warn!("SetProcessDpiAwarenessContext: {e} (may already be set)");
        }
    }

    let args_vec: Vec<String> = std::env::args().collect();
    let spawn_brain = args_vec.iter().any(|a| a == "--spawn");

    // Config: load freefall.toml, then allow CLI overrides
    let cfg = config::load();
    let brain_url = args_vec
        .windows(2)
        .find(|w| w[0] == "--url")
        .map(|w| w[1].clone())
        .or_else(|| cfg.brain.url.clone())
        .unwrap_or_else(|| ws_client::DEFAULT_BRAIN_URL.to_string());

    let _brain = if spawn_brain {
        Some(spawn_brain_process()?)
    } else {
        info!("connecting to existing brain (use --spawn to start one)");
        None
    };

    overlay::spawn();

    let WsHandle { tx, session_id, events } = ws_client::connect(&brain_url, cfg.brain.model.clone())
        .await
        .context("WebSocket connect")?;

    info!(session = %session_id, "session ready");

    send_json(&tx, "client.state", serde_json::json!({
        "held": [],
        "drive_consent": false
    }))
    .await
    .context("client.state")?;

    hotkey::spawn(tx.clone());
    tray::spawn(tx.clone());
    interrupt::spawn(tx.clone());
    capture::start(tx.clone()).context("capture::start")?;

    let tx_events = tx.clone();
    let mut event_rx = events.subscribe();
    tokio::spawn(async move {
        loop {
            match event_rx.recv().await {
                Ok(msg) => match msg.kind.as_str() {
                    "computer.label.updated" => {
                        let label = msg.data["label"].as_str().unwrap_or("").to_string();
                        info!(label = %label, "brain label");
                        overlay::send(overlay::OverlayCmd::SetLabel(label));
                    }
                    "task.updated" => {
                        let status = msg.data["status"].as_str().unwrap_or("idle");
                        let active = matches!(status, "running" | "pending");
                        overlay::send(overlay::OverlayCmd::SetActive(active));
                        interrupt::set_active(active);
                    }
                    "say" => {
                        let text = msg.data["text"].as_str().unwrap_or("").to_string();
                        info!(text = %text, "brain say");
                        overlay::send(overlay::OverlayCmd::Say(text));
                    }
                    "error" => {
                        let code = msg.data["code"].as_str().unwrap_or("?");
                        let message = msg.data["message"].as_str().unwrap_or("?");
                        warn!(code, message, "brain error");
                    }
                    "confirm.request" => {
                        let question = msg.data["question"]
                            .as_str()
                            .unwrap_or("Continue?")
                            .to_string();
                        let request_id = msg.data["request_id"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<bool>();
                        overlay::send(overlay::OverlayCmd::Confirm {
                            question,
                            tx: reply_tx,
                        });
                        let confirmed = reply_rx.await.unwrap_or(false);
                        let reply = serde_json::json!({
                            "type": "confirm.reply",
                            "data": {
                                "request_id": request_id,
                                "confirmed": confirmed
                            }
                        });
                        let _ = tx_events
                            .send(ws_client::WsMessage::Text(reply.to_string()))
                            .await;
                    }
                    _ => {}
                },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!("dropped {n} brain events (receiver too slow)");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    error!("brain event channel closed");
                    break;
                }
            }
        }
    });

    info!("win-shell running -- Ctrl+C to stop / double-Esc to cancel task");
    tokio::signal::ctrl_c().await.context("ctrl_c")?;
    info!("shutting down");
    Ok(())
}

fn spawn_brain_process() -> Result<std::process::Child> {
    // Prefer the venv binary next to this exe; fall back to PATH lookup.
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));

    // Walk up from the exe to find .venv\Scripts\freefall.exe relative to the
    // repo root (the exe lives at win-shell\target\release\).
    let venv_brain = exe_dir.as_ref().and_then(|d| {
        // Try up to 4 parent directories for the .venv sibling.
        let mut cur = d.clone();
        for _ in 0..4 {
            let candidate = cur.join(".venv").join("Scripts").join("freefall.exe");
            if candidate.exists() {
                return Some(candidate);
            }
            if !cur.pop() {
                break;
            }
        }
        None
    });

    let (cmd, args): (std::path::PathBuf, &[&str]) = if let Some(brain) = venv_brain {
        info!("spawning brain: {}", brain.display());
        (brain, &["serve"])
    } else {
        info!("spawning brain: python -m freefall serve");
        (std::path::PathBuf::from("python"), &["-m", "freefall", "serve"])
    };

    let child = std::process::Command::new(&cmd)
        .args(args)
        .stderr(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("spawn '{}' -- is freefall installed?", cmd.display()))?;

    info!(pid = child.id(), "brain process started");
    std::thread::sleep(Duration::from_secs(2));
    Ok(child)
}
