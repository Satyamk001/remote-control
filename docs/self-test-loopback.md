# Single-PC Loopback Self-Test (Option C)

Run two instances of the app on **one Windows PC** — one acting as the host, one
as the viewer — to validate the full real pipeline (DXGI capture → H.264 →
WebCodecs → canvas, input injection, audio, clipboard, file transfer, metrics)
without a second machine or LAN.

This works because:

- The two instances discover each other through a signaling server (the
  deployed server by default, or a local server at `ws://127.0.0.1:8081`).
- Each instance gets its **own Device ID** by pointing `REMOTE_CONTROL_DATA_DIR`
  at a different folder (otherwise both would share one identity and collide).
- Each instance binds its own ephemeral localhost ports, so there is no clash.

## Automated two-peer validation (recommended)

`scripts/validate-two-peer.mjs` automates the two-instance loopback test using
WebView2 CDP and Tauri IPC. It creates isolated identities/logs, launches both
peers, and asserts:

- peer discovery and verified host approval metadata (PC name, Device ID,
  platform, address, Ed25519 key)
- host rejection and the viewer's rejection message
- restricted approval (Keyboard + Files off, Remember this PC on), host-side
  permission enforcement, and an explicit "File not sent" acknowledgment when
  the host rejects a file offer (with no file written)
- trusted-device warning while Trusted Auto-Accept is OFF
- host-initiated termination without ghost reconnects
- Trusted Auto-Accept reconnect, acknowledged successful upload with matching
  SHA-256, live codec/FPS/resolution diagnostics, and viewer disconnect

From the repository root:

```powershell
# Use an already-running signaling server at ws://127.0.0.1:8081
node scripts\validate-two-peer.mjs

# Or start the local TypeScript signaling server for this run
node scripts\validate-two-peer.mjs --start-signaling

# Against a different signaling endpoint / binary / software encoder
node scripts\validate-two-peer.mjs --signaling-url ws://192.168.1.50:8081 --software-encoder
```

Useful flags: `--host-exe`, `--viewer-exe`, `--host-cdp-port` (default 9222),
`--viewer-cdp-port` (default 9223), `--timeout-ms`, `--upload-size-kb`,
`--keep-data`, and `--keep-running`. Run with `--help` for the full list.
Temporary identities and the downloaded test file are removed after a passing
run; logs and artifacts are kept on failure for diagnosis.

This script drives two processes on one PC. For a true two-machine LAN check,
use the manual steps below on each machine with
`REMOTE_CONTROL_SIGNALING_URL=ws://<host-lan-ip>:8081` set on both peers.

## Prerequisites

- Windows 10/11 with the **WebView2 Runtime** installed (standard on current
  Windows; it provides the H.264 decoder + WebCodecs the viewer needs).
- The freshly built binary: `release_build/Remote Control.exe` and
  `release_build/WebView2Loader.dll` (kept side by side).
- Internet access if using the default deployed signaling server
  (`wss://remote-control-y1jb.onrender.com`; the free Render instance may take
  a few seconds to wake on first connect), or a local signaling server at
  `ws://127.0.0.1:8081` (run `node scripts\validate-two-peer.mjs
  --start-signaling` or start `apps/signaling-server`).

## Steps

Open two terminals (PowerShell or CMD). The key is the different
`REMOTE_CONTROL_DATA_DIR` per instance.

### Terminal 1 — HOST instance

PowerShell:

```powershell
$env:REMOTE_CONTROL_DATA_DIR = "$env:TEMP\rc-host"
& ".\release_build\Remote Control.exe"
```

CMD:

```cmd
set REMOTE_CONTROL_DATA_DIR=%TEMP%\rc-host
"release_build\Remote Control.exe"
```

In this window:

1. Go to the **Host Agent** tab.
2. Note it shows a Device ID. Optionally toggle **Trusted Auto-Accept** on
   (simplifies the test so you don't have to approve from this window; it only
   applies to devices saved with **Remember this PC**).

### Terminal 2 — VIEWER instance

PowerShell:

```powershell
$env:REMOTE_CONTROL_DATA_DIR = "$env:TEMP\rc-viewer"
& ".\release_build\Remote Control.exe"
```

CMD:

```cmd
set REMOTE_CONTROL_DATA_DIR=%TEMP%\rc-viewer
"release_build\Remote Control.exe"
```

In this window:

1. Stay on the **Connect** tab.
2. Within a few seconds the host instance should appear in the device list
   (named `Host-xxxxxxxx`). Click it to connect.
3. If Trusted Auto-Accept is OFF (or the device is not remembered), switch to
   the host window and click **Approve Access**, choosing permissions and
   optionally **Remember this PC**. Remembering a PC does not itself enable
   auto-accept until **Trusted Auto-Accept** is also ON.

## What to verify

Once connected, in the viewer window:

- **Video**: you should see your own desktop mirrored (it will recursively show
  the windows — that's expected on loopback).
- **Input**: moving the mouse / typing in the viewer drives the real cursor
  (both windows are on the same desktop, so expect feedback loops — move slowly).
- **Audio**: play any system sound; the viewer should play it back.
- **Clipboard**: copy text on one side; the clipboard button syncs it.
- **File transfer**: click **Upload**, pick a file; it lands in a `downloads/`
  folder next to the exe's working directory on the "host" instance. The viewer
  only reports success after the host acknowledges completion; a host rejection
  (for example, Files permission unchecked) is shown as "File not sent".
- **Metrics HUD**: click the top-right status pill → live FPS, bitrate, RTT,
  jitter, capture/encode/decode latency.

## Tips & gotchas

- **Mouse/keyboard feedback loop**: because both apps share one physical
  desktop, injected input also affects the viewer window. For a cleaner input
  test, keep the viewer windowed and move the mouse deliberately, or test input
  last. Use the viewer's Disconnect (X) to stop.
- **Black video but input works** → WebView2/H.264 problem. Open the viewer's
  devtools console (if enabled) and look for `VideoDecoder` errors.
- **Host never appears in the list** → the signaling server may still be waking;
  wait ~10s and ensure both instances used *different* `REMOTE_CONTROL_DATA_DIR`
  values (same dir = same Device ID = collision).
- **Reset identities**: delete `%TEMP%\rc-host` and `%TEMP%\rc-viewer` to force
  fresh Device IDs.

## Logs

Run from a terminal (as above) to see `tracing` logs in that console — look for
`DXGI capture active`, `OpenH264 software encoder initialized`,
`Connected to signaling server as <DeviceId>`, and
`WASAPI loopback audio capture active`.
