//! WebSocket connection to the Python brain.
//!
//! Responsibilities:
//! - Connect (with retry) to ws://127.0.0.1:8765/v1/session
//! - Send session.create handshake → obtain session_id
//! - Pump an internal mpsc channel to the write half (frames + JSON events)
//! - Receive brain events:
//!   - computer.commands → dispatch to act::handle_commands
//!   - everything else   → broadcast via event_tx for main.rs to log / handle
//!
//! Pitfall: tokio-tungstenite requires the stream to be driven inside a tokio
//! task.  We split the stream and run the reader and writer in separate tasks
//! so neither blocks the other.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use crate::protocol::{
    BrainMsg, ClientMsg, FrameMetaData, SessionCreateData, SessionCreatedData,
};

pub const DEFAULT_BRAIN_URL: &str = "ws://127.0.0.1:8765/v1/session";
const CONNECT_RETRY_S: u64 = 1;
const CONNECT_TIMEOUT_S: u64 = 30;

/// Messages the rest of the app sends to the brain.
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
}

/// Handle to the live WebSocket session returned by `connect`.
pub struct WsHandle {
    /// Caller sends outbound messages here.
    pub tx: mpsc::Sender<WsMessage>,
    /// Session id assigned by the brain.
    pub session_id: String,
    /// Subscribe to receive parsed brain events (lossy if the receiver is slow).
    pub events: broadcast::Sender<BrainMsg>,
}

/// Connect to the brain, complete the session handshake, and start background
/// pump tasks. Retries the TCP connection for up to CONNECT_TIMEOUT_S.
pub async fn connect(url: &str, model: Option<String>) -> Result<WsHandle> {
    let ws_stream = connect_with_retry(url).await?;

    let (mut write, mut read) = ws_stream.split();

    // ── 1. Send session.create ───────────────────────────────────────────────
    let mut create_data = SessionCreateData::default();
    let descs = crate::capture::enumerate_monitor_descs();
    if !descs.is_empty() {
        create_data.displays = descs
            .into_iter()
            .map(|d| crate::protocol::DisplayInfo {
                id: d.id, x: d.x, y: d.y, width: d.width, height: d.height, dpi: d.dpi,
            })
            .collect();
    }
    create_data.model = model;
    let create_msg = ClientMsg::new("session.create", create_data)
        .to_json()
        .context("serialize session.create")?;
    write
        .send(Message::Text(create_msg.into()))
        .await
        .context("send session.create")?;

    // ── 2. Await session.created ─────────────────────────────────────────────
    let session_id = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(msg) = read.next().await {
            match msg? {
                Message::Text(text) => {
                    let v: Value = serde_json::from_str(&text)?;
                    if v["type"] == "session.created" {
                        let data: SessionCreatedData =
                            serde_json::from_value(v["data"].clone())?;
                        info!(
                            session = %data.session,
                            brain = %data.brain.as_deref().unwrap_or("?"),
                            provider = %data.provider.as_deref().unwrap_or("?"),
                            "brain handshake complete"
                        );
                        return Ok::<String, anyhow::Error>(data.session);
                    }
                }
                Message::Close(_) => bail!("brain closed the connection"),
                _ => {}
            }
        }
        bail!("stream ended before session.created")
    })
    .await
    .context("session.created timeout")??;

    // ── 3. Set up channels ───────────────────────────────────────────────────
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<WsMessage>(256);
    let (event_tx, _) = broadcast::channel::<BrainMsg>(64);

    // ── 4. Writer task ───────────────────────────────────────────────────────
    tokio::spawn(async move {
        while let Some(msg) = outbound_rx.recv().await {
            let result = match msg {
                WsMessage::Text(t) => write.send(Message::Text(t.into())).await,
                WsMessage::Binary(b) => write.send(Message::Binary(b.into())).await,
            };
            if let Err(e) = result {
                warn!("ws write error: {e}");
                break;
            }
        }
        debug!("ws writer done");
    });

    // ── 5. Reader task ───────────────────────────────────────────────────────
    // Clone outbound_tx so the reader can hand it to act::handle_commands.
    let event_tx_clone = event_tx.clone();
    let reader_tx = outbound_tx.clone();
    tokio::spawn(async move {
        while let Some(msg) = read.next().await {
            match msg {
                Ok(Message::Text(text)) => {
                    // Parse as a generic Value first so we can route on "type".
                    let v: Value = match serde_json::from_str(&text) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("unparseable brain message: {e}");
                            continue;
                        }
                    };
                    let kind = v["type"].as_str().unwrap_or("").to_string();
                    if kind == "computer.commands" {
                        // Dispatch to the act executor; reply sent on completion.
                        let cmds = v["data"]["cmds"].clone();
                        let tx_for_cmd = reader_tx.clone();
                        tokio::spawn(async move {
                            crate::act::handle_commands(cmds, tx_for_cmd).await;
                        });
                    } else {
                        // Broadcast all other events to subscribers in main.rs.
                        match serde_json::from_value::<BrainMsg>(v) {
                            Ok(evt) => {
                                debug!(kind = %evt.kind, "brain event");
                                let _ = event_tx_clone.send(evt);
                            }
                            Err(e) => warn!("failed to parse brain event: {e}"),
                        }
                    }
                }
                Ok(Message::Close(_)) | Err(_) => {
                    warn!("brain connection closed");
                    break;
                }
                _ => {}
            }
        }
        debug!("ws reader done");
    });

    Ok(WsHandle {
        tx: outbound_tx,
        session_id,
        events: event_tx,
    })
}

/// Retry TCP connection to the brain for up to CONNECT_TIMEOUT_S.
async fn connect_with_retry(url: &str) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(CONNECT_TIMEOUT_S);
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match connect_async(url).await {
            Ok((stream, _)) => {
                info!("connected to brain on attempt {attempt}");
                return Ok(stream);
            }
            Err(e) => {
                if tokio::time::Instant::now() >= deadline {
                    bail!("could not connect to brain after {CONNECT_TIMEOUT_S}s: {e}");
                }
                if attempt == 1 {
                    info!("waiting for brain at {url}…");
                }
                tokio::time::sleep(Duration::from_secs(CONNECT_RETRY_S)).await;
            }
        }
    }
}

/// Helper: send a JSON event to the brain.
pub async fn send_json<T: serde::Serialize>(tx: &mpsc::Sender<WsMessage>, kind: &str, data: T) -> Result<()> {
    let json = ClientMsg::new(kind, data).to_json()?;
    tx.send(WsMessage::Text(json)).await.context("send_json channel closed")
}

/// Helper: send a media.frame.meta after a binary frame.
pub async fn send_frame_meta(tx: &mpsc::Sender<WsMessage>, seq: u32) -> Result<()> {
    send_json(tx, "media.frame.meta", FrameMetaData { seq, display: 1 }).await
}
