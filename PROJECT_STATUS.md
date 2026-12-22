# Project Status

## Phases Completed

- **Phase 0 (Architecture + Repository)**: Monorepo established, boundaries defined, minimal Tauri/React/Node scaffolding completed.
- **Phase 1 (Rust Networking Foundation)**: Basic networking foundation built, including TCP/UDP transports, binary serialization, error handling, protocol definition, and async connection management.
- **Phase 2 (Windows Screen Capture)**: Desktop Duplication API (DXGI) wrapper implemented with a generic `ScreenCapture` trait, structured frame definition, and a diagnostic diagnostic executable.
- **Phase 3 (LAN Screen Streaming)**: Integrated `video` abstractions (Encoder, Decoder, Packetizer) and established the core host and client streaming pipelines in `remote-core`.
- **Phase 5 (WebRTC Media + Data Plane)**: Established WebRTC `PeerConnection` for video streaming, `RTCDataChannel` for remote input, and manual JSON signaling fallback for local development.
- **Phase 6 (Node.js Signaling)**: Built a TypeScript/WebSocket signaling server to negotiate SDP and ICE exchanges between hosts and viewers, complete with session management and Jest unit tests.
- **Phase 7 (Internet P2P)**: Integrated STUN servers (`stun:stun.l.google.com:19302`) and ICE candidate logging for public internet traversal. Documented NAT traversal expectations and limitations in `docs/decisions.md`.
- **Phase 8 (TURN Fallback)**: Added `coturn` Docker configuration, configured WebRTC with authenticated TURN credentials (`127.0.0.1:3478`), and enhanced ICE logging to detect `relay` candidates vs direct P2P candidates.
- **Phase 9 (Authentication & Security)**: Secured the signaling server with IP rate limiting and audit logging. Added a `Permissions` bitflag to the network protocol (blocking Terminal/File access) and implemented a simulated `[y/N]` host approval terminal prompt. Implemented Device Identity using `ed25519-dalek` for persistent identity keys.
- **Phase 10 (Clipboard & File Transfer)**: Implemented chunked, CRC32-verified file transfers with strict path traversal protection, dropping files into a generic `downloads` directory. Integrated the `arboard` crate for cross-platform clipboard synchronization, fully bound by the host `Permissions` model over the WebRTC DataChannel.
- **Phase 11 (Audio & Multiple Monitors)**: Implemented system audio loopback capture using `cpal` and lock-free ringbuffers to stream audio packets over the WebRTC connection. Upgraded the DXGI capture module to enumerate physical monitors (`list_monitors()`) and added hot-swapping functionality to switch displays instantly without tearing down the WebRTC connection.
- **Phase 12 (Low-Latency & Hardware Encoding)**: Architected the `HardwareVideoEncoder` (mocked for WSL) and a fast-deflate `SoftwareVideoEncoder` fallback. Integrated a `MetricsTracker` to profile end-to-end latencies and built an Adaptive Congestion Control loop to dynamically shift between 60 FPS and 30 FPS based on network RTT and encode times.
- **Phase 13 (Tauri + React + MeetUI Client)**: Constructed the production-style desktop client GUI. Bootstrapped Tauri with React, TypeScript, and Tailwind CSS. Implemented MeetUI-inspired aesthetic components and built the main application views (Dashboard, Active Session, Diagnostics) with Tauri IPC bridges communicating with the Rust backend.
- **Phase 14 (Host Agent UI)**: Integrated the Host Agent Interface natively into the unified Tauri desktop client. Built the `HostAgentPanel` to display the local Device ID, intercept incoming connection requests, and visually monitor active remote sessions (displaying connected clients, permissions, and network metrics) with forceful termination capabilities.
- **Phase 15 (Packaging & Distribution)**: Implemented a cross-platform release architecture via WSL. Created a portable standalone release archive (ZIP) containing the natively compiled `x86_64-pc-windows-gnu` binary and `WebView2Loader.dll` dependency to circumvent MSVC/WiX restrictions on the host.
- **Phase 16 (Reliability & Auto-Reconnection)**: Designed and implemented the self-healing reconnection architecture. Wired up Tauri IPC `connection_state_changed` events so the Rust host can signal network drops, and the React frontend responds by rendering an automated "Reconnecting..." overlay instead of abruptly terminating the session.
- **Phase 17 (Security Identity Integration)**: Connected the `ed25519-dalek` cryptographic identity engine (from Phase 9) to the Tauri desktop client. The backend now dynamically generates, persists, and loads a unique cryptographic keypair into Tauri's managed state. The `get_local_device_id` IPC command was updated to return the true hex-encoded public key to the React UI, replacing previous hardcoded mocks.
- **Phase 18 (Signaling Integration)**: Replaced mocked device lists with real-time peer discovery. Upgraded the Node.js signaling server to support host listing. Built a `tokio-tungstenite` WebSocket `SignalingClient` in the Rust `networking` crate. The Tauri backend now natively connects to the signaling server on startup, registers its cryptographic Device ID, and serves live network peers to the React Dashboard via the `get_devices` IPC command.
- **Phase 19 (Final Architecture Review)**: Conducted a comprehensive structural audit of the entire monorepo. Eliminated dead code warnings across crates via `cargo fix`. Verified strict boundary separation between Presentation, Application, and Platform layers. Produced the official `docs/final-architecture.md` system specification covering all 13 required pipelines (Data, Video, Input, WebRTC, Security, Deployment).
- **Phase 20 (WebRTC Native Tunneling)**: Removed the mocked connection logic and successfully wired the UI into the Rust `webrtc` crate. Engineered true P2P network tunnels directly negotiating `sdp_offer` over the signaling server.
- **Phase 21 (Interactive Session Approval)**: Implemented the host authorization gate. Emits IPC events to the React frontend to display a secure `[Accept] / [Reject]` interactive prompt when an incoming connection is intercepted.
- **Phase 22 (Data Channel Integration)**: Multiplexed binary payloads traversing the WebRTC `RTCDataChannel`. Created a unified `DataPacket` binary enum to pipe client keystrokes, mouse movements, and auxiliary packets across the network.
- **Phase 23 (Tauri Video Rendering Pipeline)**: Solved the Tauri WebView limitation by implementing an internal binary stream loopback HTTP server (`127.0.0.1:0`), successfully rendering the Rust video frame buffers directly into the React `<img src>` elements dynamically.
- **Phase 24 (MVP Polish)**: Implemented robust teardown logic when clients disconnect. Synchronized the Host and Client clipboard using the `arboard` crate across the DataChannel. Integrated live performance telemetry polling (RTT, FPS, Bitrate) straight from the WebRTC stats API into the React UI dashboard.
- **Phase 25 (Hardware Acceleration)**: Engineered the architectural foundation for a zero-copy DXGI-to-VRAM video pipeline. Integrated the `windows` crate bindings for Microsoft's COM APIs (DXGI, Direct3D11, Media Foundation) and gracefully implemented WSL-fallback mechanisms to maintain local testing compatibility.

## Post-Phase Hardening (Real Implementations)

The 25 numbered phases built the full architecture, but several pipelines were
mocked. These are being replaced with real implementations:

- **Real input injection** (DONE): `crates/input` now uses Win32 `SendInput`
  (mouse move/button/scroll, keyboard) under the no-admin constraint, wired into
  the host data loop. Verified via WSL cross-compile.
- **Real screen capture** (DONE): `crates/screen-capture/dxgi.rs` performs true
  DXGI Desktop Duplication CPU readback (staging texture + row de-padding),
  replacing the previous fake black buffer. Verified via WSL cross-compile.
- **Configurable endpoints** (DONE): signaling URL, STUN, and TURN are now
  environment-driven (`REMOTE_CONTROL_SIGNALING_URL`, `REMOTE_CONTROL_STUN_URL`,
  `REMOTE_CONTROL_TURN_URL` / `_USER` / `_PASS`). See `docs/configuration.md`.
  Previously the TURN relay was hardcoded to `127.0.0.1` with test creds.
- **Real H.264 video** (DONE): `crates/video/src/h264.rs` encodes DXGI BGRA
  frames to Annex-B H.264; the host streams length+keyframe-flag framed access
  units; the viewer decodes with the WebCodecs `VideoDecoder` to a canvas.
  Replaced the JPEG/MJPEG shortcut.
- **Hardware video encoding** (DONE): `crates/video/src/h264_mf.rs` uses
  Windows Media Foundation hardware H.264 encoder MFTs (Intel Quick Sync,
  NVIDIA NVENC, AMD AMF) through `MFTEnumEx` with asynchronous MFT event
  handling, NV12 conversion, low-latency CBR, no B-frames, forced IDR keyframes,
  and Annex-B/SPS/PPS normalization. `H264Encoder` prefers hardware per
  resolution and automatically falls back to OpenH264 on initialization,
  runtime failure, or when `REMOTE_CONTROL_DISABLE_HARDWARE_ENCODER` is set.
  Verified on this machine's Intel UHD Graphics 770 Quick Sync MFT: 16 encoder
  and utility tests pass, including real 640x360 and 1920x1080 hardware encodes
  decoded by OpenH264, forced mid-stream keyframes, resolution-change
  reinitialization, and automatic fallback for unsupported tiny frames. A
  release-build 1920x1080 loopback benchmark averaged about 13 ms/frame
  (including CPU NV12 conversion), leaving headroom within the 16.7 ms 60 fps
  budget on this machine.
- **Adaptive bitrate + real RTT** (DONE): app-level ping/pong over the data
  channel measures real RTT (EWMA-smoothed) and drives an adaptive capture
  frame-rate; the previous fake latency value is removed.
- **Audio wiring** (DONE): `cpal` WASAPI loopback is wired into the live session
  over a dedicated `audio-stream` channel. The host advertises its real format
  via an "RCAF" header (sample rate + channels); the viewer plays PCM via the
  Web Audio API. Mute is honored host-side via `DataPacket::ToggleAudio`.
- **File transfer wiring** (DONE): viewer -> host upload via the Upload button
  uses an acknowledged protocol (`FileOffer` / `FileAccepted` / `FileRejected`,
  16KB CRC32 chunks, `FileComplete` / `FileCompleteAck` / `FileFailed`); the
  host reassembles with `remote_core::transfer::FileReceiver` (seq + checksum +
  path-traversal guard) into `./downloads`. The viewer reports success only
  after host completion acknowledgment and shows the rejection/failure reason
  instead of claiming the file was sent.
- **Per-stage metrics** (DONE): `get_diagnostics` now returns real
  host-measured capture + encode latency, resolution, RTT jitter, and a
  viewer-reported WebCodecs decode latency, in addition to FPS/bitrate/RTT.
  Packet loss is reported as reliable (SCTP retransmits).

- **Session lifecycle + reconnect** (DONE): real WebRTC peer-state events drive
  the viewer UI; ICE-restart renegotiation is supported; the signaling client
  reconnects with backoff and resumes its host session ID; the signaling server
  keeps a detached session's viewer association briefly for host resume, relays
  host rejections (`session_rejected`), and no longer expires live host sessions.
- **Cryptographic peer authentication** (DONE): every SDP offer carries a signed
  Ed25519 `viewerAuth` proof and every answer a signed `hostAuth` proof binding
  session ID, device ID, full public key, metadata, timestamp, and one-time
  nonce. Hosts reject missing/stale/replayed/invalid offers; viewers verify the
  host's advertised public key. Host approval shows a Verified badge + key
  fingerprint. Unit tests cover sign/verify/tamper rejection.
- **Real host-granted permissions + trusted devices** (DONE): approval UI lets
  the host toggle Display/Mouse/Keyboard/Clipboard/Files/Audio and the Rust host
  loops enforce them. "Remember this PC" stores verified public keys locally in
  `trusted_devices.json`; trusted auto-accept only applies to remembered devices
  when **Trusted Auto-Accept** is also ON, and can be revoked from the host
  panel. The UI explicitly states both conditions and warns when remembered
  devices still require approval because auto-accept is OFF.
- **Repeatable two-peer validation** (DONE): `scripts/validate-two-peer.mjs`
  launches isolated host/viewer instances, drives both via WebView2 CDP, and
  asserts discovery, approval metadata, rejection, permission enforcement, file
  accept/reject acknowledgments with SHA-256 verification, trusted auto-accept
  reconnect, termination, diagnostics, and cleanup. See
  `docs/self-test-loopback.md`.
- **Clipboard + multi-monitor** (DONE): `sync_clipboard` command implemented;
  viewer discovers host monitors through the data channel and cycles real
  monitors instead of toggling a hardcoded index.
- **TURN deployment hardening** (DONE): `docker-compose.turn.yml` requires
  credentials from the environment, adds long-term credentials/fingerprint and
  peer-IP guards, and `docs/configuration.md` documents secure deployment.

## Remaining Work Toward the Goal (1080p low-latency workstation)

- **Real-hardware verification**: the hardware encoder and H.264 stream have
  been verified in isolation on this machine's Quick Sync MFT, including
  OpenH264 decode of real hardware frames. The full loopback two-peer Windows
  workflow is automated and passing with `scripts/validate-two-peer.mjs`
  (discovery, signed approval, permissions, file acknowledgments/SHA-256,
  trusted auto-accept, termination, live hardware telemetry, diagnostics).
  True two-machine LAN validation still needs a second physical Windows machine;
  audio sync and multi-monitor switching remain manual loopback checks.
- **Known robustness gaps**: audio format header relies on send/connect ordering
  (no explicit handshake); file upload passes the whole buffer through IPC.

## Current Focus

End-to-end smoke test on real Windows hardware (host + viewer + signaling):
verify hardware H.264 encode and WebView2 render, input, audio, clipboard,
monitor switching, and file transfer actually work over LAN, then internet
(Machine 3).

## Known Issues / Limitations

- **Environment**: The Rust `msvc` toolchain is installed, but the Windows C++ Build Tools (providing `link.exe`) are missing on the host, causing native `cargo build` to fail.
- **Observation & Workaround**: To overcome this limitation, we successfully shifted the entire build pipeline to **WSL (Windows Subsystem for Linux)**. We utilized cross-compilation via the GNU toolchain (`x86_64-pc-windows-gnu`) to bypass the MSVC dependency entirely. We consistently ran builds using:

  ```bash
  wsl bash -c "cd '/mnt/d/.../remote-control' && CARGO_TARGET_DIR=/tmp/target-wsl ~/.cargo/bin/cargo build --target x86_64-pc-windows-gnu"
  ```

  By moving the `CARGO_TARGET_DIR` to `/tmp/target-wsl` within the native Linux filesystem, we also circumvented NTFS cross-OS file locking/performance issues, enabling rapid iteration and ensuring all phases (1 through 11) successfully compiled into runnable Windows executables without requiring Administrator privileges to install Visual Studio.

## Environment Notes

- **Rust Toolchain**: `stable-x86_64-pc-windows-msvc` installed.
- **Node.js**: v24.14.0
- **NPM**: 11.9.0
