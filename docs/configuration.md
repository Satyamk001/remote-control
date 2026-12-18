# Runtime Configuration

The desktop client and signaling server are configured via environment
variables. All variables are optional and fall back to the defaults below, so
the app runs with zero configuration against the deployed public signaling
server.

## Desktop client (Tauri / Rust)

Set these in the environment that launches the `.exe`.

| Variable | Default | Purpose |
| --- | --- | --- |
| `REMOTE_CONTROL_SIGNALING_URL` | `wss://remote-control-y1jb.onrender.com` | WebSocket signaling endpoint. Point this at a self-hosted/LAN server, e.g. `ws://192.168.1.50:8081`. |
| `REMOTE_CONTROL_STUN_URL` | `stun:stun.l.google.com:19302` | STUN server for direct P2P ICE resolution. |
| `REMOTE_CONTROL_TURN_URL` | *(unset — TURN disabled)* | TURN relay URL for symmetric-NAT fallback, e.g. `turn:relay.example.com:3478`. TURN is only added to the ICE config when this is set. |
| `REMOTE_CONTROL_TURN_USER` | *(empty)* | TURN username (required if `REMOTE_CONTROL_TURN_URL` is set). |
| `REMOTE_CONTROL_TURN_PASS` | *(empty)* | TURN credential/password. |
| `REMOTE_CONTROL_DISABLE_HARDWARE_ENCODER` | *(unset — hardware enabled)* | Set to `1`, `true`, `yes`, or `on` to skip Windows Media Foundation hardware H.264 encoder MFTs and force the OpenH264 software encoder. |

### Hardware H.264 encoding (host)

On Windows hosts, the encoder first looks for a hardware H.264 encoder MFT
(Intel Quick Sync, NVIDIA NVENC, or AMD AMF) through Media Foundation. Frames
are converted from captured BGRA/RGBA to NV12 on the CPU and sent to the MFT in
low-latency CBR mode with no B-frames; output is normalized to Annex-B H.264
with SPS/PPS before IDR frames so the existing WebCodecs viewer pipeline is
unchanged. If no hardware MFT is available, the current dimensions are rejected,
the encoder reports an error, or encoding times out, the host automatically
falls back to OpenH264 for that capture. On resolution changes (for example,
monitor switching) a fresh hardware encoder is created and the new resolution
starts with a keyframe.

The nominal hardware target is CBR at `pixels * fps / 12` bits per second,
clamped to 1–16 Mbps (about 10.4 Mbps for 1920x1080 at 60 fps), with a forced
keyframe every second. Set `REMOTE_CONTROL_DISABLE_HARDWARE_ENCODER=1` when
troubleshooting a GPU driver or when deterministic software encoding is
required. Hardware acceleration is only used on Windows; other targets always
use OpenH264.

### Example: fully self-hosted LAN test

```bash
# On both host and viewer machines
set REMOTE_CONTROL_SIGNALING_URL=ws://192.168.1.50:8081
```

### Example: internet test with a TURN relay

```bash
set REMOTE_CONTROL_TURN_URL=turn:relay.example.com:3478
set REMOTE_CONTROL_TURN_USER=myuser
set REMOTE_CONTROL_TURN_PASS=mysecret
```

> Note: the previous build hardcoded `turn:127.0.0.1:3478` with test
> credentials, which was only reachable on the dev machine. TURN now defaults
> to disabled; configure the variables above to enable relay fallback for real
> cross-network sessions.

## Signaling server (Node.js)

| Variable | Default | Purpose |
| --- | --- | --- |
| `PORT` | `8081` | WebSocket listen port. |

```bash
cd apps/signaling-server
PORT=8081 npm start
```

A `coturn` TURN server template is also provided via `docker-compose.turn.yml`
for relay fallback. Credentials are mandatory environment variables:

```bash
TURN_USER=rcuser TURN_PASS='long-random-secret' TURN_REALM=relay.example.com \
  docker compose -f docker-compose.turn.yml up -d
```

On Windows (PowerShell), set the variables first with `$env:TURN_USER`,
`$env:TURN_PASS`, and `$env:TURN_REALM`, then run `docker compose -f
docker-compose.turn.yml up -d`. For internet-facing deployments, terminate TURN
over TLS (`turns:` on port 5349) with a real certificate and open UDP/TCP 3478
plus the relay port range (49152–65535).

## Security note (device authentication)

Desktop peers exchange signed Ed25519 handshake proofs (`viewerAuth` on SDP
offers, `hostAuth` on SDP answers). The host rejects offers with missing,
stale, replayed, or invalid signatures, and viewers verify the host's public
key from the hosts list before accepting an answer. Trusted unattended access
only auto-accepts devices explicitly remembered by the host; trusted keys are
stored in `trusted_devices.json` in the app data directory (`identity.key`
holds the private key and is never transmitted).
