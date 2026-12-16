# win-shell

Windows host process for the Freefall AI brain. Written in Rust, targets Windows only.

## What it does

- Connects to the Freefall Python brain via WebSocket
- Captures the screen (Windows Graphics Capture API)
- Registers global hotkeys
- Shows an overlay (label, task status, speech bubbles, confirm dialogs)
- Manages a system tray icon
- Stores API keys in Windows Credential Manager

## Build

```
cargo build --release
```

The binary ends up at `target/release/win-shell.exe`.

## Run

```
# Connect to an already-running brain
win-shell.exe

# Start the brain first, then connect
win-shell.exe --spawn

# Connect to a non-default brain URL
win-shell.exe --url ws://host:port/v1/session

# Store an API key in Credential Manager
win-shell.exe key set [<name>]

# Remove a key
win-shell.exe key delete [<name>]
```

Default key name is `nvidia_api_key`; keys are stored under the `Freefall/` prefix.

## Logging

Set `RUST_LOG=debug` (or `trace`) for verbose output. Default level is `info`.

## Module layout

| File | Purpose |
|---|---|
| `src/main.rs` | Entry point; routes CLI args, wires all subsystems |
| `src/ws_client.rs` | WebSocket connection to the brain |
| `src/protocol.rs` | Shared message types |
| `src/capture.rs` | Screen capture via Windows Graphics Capture |
| `src/hotkey.rs` | Global hotkey registration and dispatch |
| `src/overlay.rs` | HUD overlay window (label, say, confirm) |
| `src/tray.rs` | System tray icon and menu |
| `src/keystore.rs` | Windows Credential Manager read/write/delete |
| `src/act.rs` | Action execution (keyboard, mouse, etc.) |

## Key dependencies

- `tokio` — async runtime
- `tokio-tungstenite` — WebSocket client
- `windows` — Windows API bindings (WGC, Direct3D, input, credentials)
- `image` — JPEG encoding for screen frames
- `rpassword` — secure terminal password input for `key set`

## Notes

- DPI awareness is set to `PER_MONITOR_AWARE_V2` at startup, matching the Python brain's behaviour.
- `--spawn` waits 2 s after launching the brain before connecting; that delay is a fixed sleep, not a readiness check.
- Credential Manager entries live under the target name `Freefall/<key-name>`.
