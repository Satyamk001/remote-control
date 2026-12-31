#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use networking::signaling::{AuthProof, SignalingClient, SignalingEvent, ViewerInfo};
use networking::protocol::Permissions;
use tracing::{info, error, warn};
use tokio::net::TcpListener;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tauri::Manager;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::collections::{HashMap, HashSet};

static BYTES_SENT: AtomicUsize = AtomicUsize::new(0);
static BYTES_RECEIVED: AtomicUsize = AtomicUsize::new(0);
static CURRENT_BITRATE: AtomicUsize = AtomicUsize::new(0);
static CURRENT_FPS: AtomicUsize = AtomicUsize::new(0);
static FRAMES_SENT: AtomicUsize = AtomicUsize::new(0);
static CURRENT_LATENCY: AtomicUsize = AtomicUsize::new(42);
/// Viewer-controlled audio mute. When true, the host stops shipping audio PCM.
static AUDIO_MUTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Host-measured per-stage telemetry (microseconds / packed values).
static ENCODE_LATENCY_US: AtomicUsize = AtomicUsize::new(0);
static CAPTURE_LATENCY_US: AtomicUsize = AtomicUsize::new(0);
static RTT_JITTER_MS: AtomicUsize = AtomicUsize::new(0);
/// Current capture resolution, packed as (width << 16) | height.
static CURRENT_RESOLUTION: AtomicUsize = AtomicUsize::new(0);
/// Viewer-reported decode latency (microseconds), set via report_decode_latency.
static DECODE_LATENCY_US: AtomicUsize = AtomicUsize::new(0);
/// Monotonically increasing session/capture generation. Each capture thread
/// records the generation it was started with and exits once the global value
/// advances (a new session started or the current one was terminated). This
/// guarantees the DXGI duplication is released before the next session tries to
/// acquire it — otherwise the new session fails and falls back to the mock
/// gradient generator.
static CAPTURE_GENERATION: AtomicUsize = AtomicUsize::new(0);
/// Viewer-selected video codec: 0 = H.264 (WebCodecs), 1 = MJPEG (fallback for
/// webviews without WebCodecs, e.g. WebKitGTK on Linux). Default H.264.
static VIDEO_CODEC: AtomicUsize = AtomicUsize::new(0);
/// Viewer-side session generation. Incremented for every new outgoing
/// connection and whenever the viewer session ends. State watchers and data
/// loops from an older generation stop instead of mutating the current
/// session or sending ICE-restart offers for a finished session.
static VIEWER_SESSION_GEN: AtomicUsize = AtomicUsize::new(0);
/// Label of the encoder actually active in the host capture loop.
static CURRENT_CODEC: Mutex<String> = Mutex::new(String::new());
/// Latest host telemetry forwarded to the viewer over the data channel, with
/// the local receive instant (so stale stats from a dead session expire).
static REMOTE_STATS: Mutex<Option<(std::time::Instant, SessionStats)>> = Mutex::new(None);

/// Host telemetry snapshot sent to the viewer once per second.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
pub struct SessionStats {
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub rtt_ms: u32,
    pub jitter_ms: u32,
    pub capture_us: u32,
    pub encode_us: u32,
    pub width: u32,
    pub height: u32,
    pub codec: String,
}

fn set_current_codec(name: &str) {
    if let Ok(mut label) = CURRENT_CODEC.lock() {
        if label.as_str() != name {
            *label = name.to_string();
        }
    }
}

fn sync_codec_label(encoder: &(dyn video::VideoEncoder + Send), last: &mut String) {
    let label = encoder.codec_name();
    if label != *last {
        set_current_codec(&label);
        *last = label;
    }
}

fn current_codec_label() -> String {
    CURRENT_CODEC
        .lock()
        .map(|label| {
            if label.is_empty() {
                "—".to_string()
            } else {
                label.clone()
            }
        })
        .unwrap_or_else(|_| "—".to_string())
}

fn clear_remote_stats() {
    if let Ok(mut stats) = REMOTE_STATS.lock() {
        *stats = None;
    }
}

fn collect_session_stats() -> SessionStats {
    let res = CURRENT_RESOLUTION.load(Ordering::Relaxed);
    SessionStats {
        fps: CURRENT_FPS.load(Ordering::Relaxed) as u32,
        bitrate_kbps: CURRENT_BITRATE.load(Ordering::Relaxed) as u32,
        rtt_ms: CURRENT_LATENCY.load(Ordering::Relaxed) as u32,
        jitter_ms: RTT_JITTER_MS.load(Ordering::Relaxed) as u32,
        capture_us: CAPTURE_LATENCY_US.load(Ordering::Relaxed) as u32,
        encode_us: ENCODE_LATENCY_US.load(Ordering::Relaxed) as u32,
        width: ((res >> 16) & 0xFFFF) as u32,
        height: (res & 0xFFFF) as u32,
        codec: current_codec_label(),
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub enum DataPacket {
    Input(input::InputEvent),
    Clipboard(String),
    SwitchMonitor(u8),
    Disconnect,
    /// Latency probe sent by the host. `nonce` round-trips so stale replies are
    /// ignored; `ts_micros` is the host's send time (monotonic epoch micros).
    Ping { nonce: u64, ts_micros: u64 },
    /// Echo of a `Ping`, sent by the viewer, carrying the original fields back.
    Pong { nonce: u64, ts_micros: u64 },
    /// Viewer -> host: mute/unmute system audio capture.
    ToggleAudio { muted: bool },
    /// Viewer -> host: begin a file upload. `size` is total bytes.
    FileOffer { file_id: String, filename: String, size: u64 },
    /// Viewer -> host: a sequential chunk of the file, CRC32-checked.
    FileChunk { file_id: String, seq: u64, data: Vec<u8>, checksum: u32 },
    /// Viewer -> host: finalize the file (rename .part -> final).
    FileComplete { file_id: String },
    /// Viewer -> host: select the video codec ("h264" or "mjpeg").
    SetCodec { codec: String },
    /// Viewer -> host: ask for the current list of host monitors.
    RequestMonitors,
    /// Host -> viewer: human-readable list of available host monitors.
    MonitorList { monitors: Vec<String> },
    /// Host -> viewer: live host-side capture/encode/network telemetry.
    Stats(SessionStats),
    /// Host -> viewer: file offer accepted; chunks may follow.
    FileAccepted { file_id: String },
    /// Host -> viewer: file offer rejected (permission denied, collision, etc.).
    FileRejected { file_id: String, reason: String },
    /// Host -> viewer: file transfer finalized on host disk.
    FileCompleteAck { file_id: String },
    /// Host -> viewer: transfer failed after acceptance.
    FileFailed { file_id: String, reason: String },
}

/// Host acknowledgments routed from the viewer data loop back to `send_file`.
#[derive(Debug)]
enum FileAck {
    Accepted,
    Rejected(String),
    Complete,
    Failed(String),
}

fn format_transfer_error(err: &remote_core::transfer::TransferError) -> String {
    use remote_core::transfer::TransferError;
    match err {
        TransferError::PathTraversal => "Invalid filename".to_string(),
        TransferError::FileExists => "A file with that name already exists on the host".to_string(),
        TransferError::ChecksumMismatch => "A file chunk failed checksum validation".to_string(),
        TransferError::InvalidState => "The upload sequence was invalid or incomplete".to_string(),
        TransferError::Io(_) => format!("The host could not write the file ({})", err),
    }
}

async fn resolve_file_ack(app: &tauri::AppHandle, file_id: &str, ack: FileAck) {
    let session = app.state::<AppSession>();
    let pending = session.file_acks.lock().await;
    if let Some(tx) = pending.get(file_id) {
        let _ = tx.send(ack);
    }
}

fn list_local_monitors() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        let monitors = screen_capture::dxgi::WindowsScreenCapture::list_monitors();
        if monitors.is_empty() {
            vec!["Display 1".to_string()]
        } else {
            monitors
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec!["Display 1".to_string()]
    }
}

/// Monotonic-ish timestamp in microseconds since the UNIX epoch, used for RTT.
fn now_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Frame an encoded H.264 access unit for the viewer's binary stream.
///
/// Wire format (little-endian): `[u8 flags][u32 payload_len][payload]`.
/// `flags` bit0 = keyframe (IDR). This lets the viewer's WebCodecs decoder
/// split the continuous byte stream back into discrete `EncodedVideoChunk`s and
/// tag key vs delta frames without parsing the Annex-B start codes itself.
fn frame_h264(payload: &[u8], is_keyframe: bool) -> Vec<u8> {
    // Wire format: ["RCV1"][u8 flags][u32 LE len][payload]. The magic lets the
    // viewer resync if it ever starts mid-frame (reconnect / codec switch).
    let mut out = Vec::with_capacity(9 + payload.len());
    out.extend_from_slice(b"RCV1");
    out.push(if is_keyframe { 1u8 } else { 0u8 });
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Maximum payload bytes per data-channel chunk. WebRTC SCTP data channels cap
/// the per-message size (webrtc-rs negotiates ~64 KB by default), so a full
/// 1080p MJPEG frame (hundreds of KB) sent as one message is silently rejected
/// — which is exactly why large frames never reached the viewer while tiny
/// input events always did. We split each framed access unit into sub-cap
/// chunks and reassemble on the viewer.
const VIDEO_CHUNK_PAYLOAD: usize = 16 * 1024;

/// Split one already-framed access unit (`frame_h264` output) into transport
/// chunks for the data channel. Each chunk is:
///
///   ["RCVC"][u32 LE frame_id][u16 LE index][u16 LE count][u32 LE len][payload]
///
/// The viewer reassembles chunks by `frame_id` and, once `count` chunks have
/// arrived, concatenates their payloads back into the original `RCV1` frame and
/// hands it to the existing loopback stream unchanged.
fn chunk_video_frame(frame_id: u32, framed: &[u8]) -> Vec<Vec<u8>> {
    let total = framed.len();
    let count = ((total + VIDEO_CHUNK_PAYLOAD - 1) / VIDEO_CHUNK_PAYLOAD).max(1) as u16;
    let mut chunks = Vec::with_capacity(count as usize);
    for index in 0..count {
        let start = index as usize * VIDEO_CHUNK_PAYLOAD;
        let end = (start + VIDEO_CHUNK_PAYLOAD).min(total);
        let payload = &framed[start..end];
        let mut out = Vec::with_capacity(16 + payload.len());
        out.extend_from_slice(b"RCVC");
        out.extend_from_slice(&frame_id.to_le_bytes());
        out.extend_from_slice(&index.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        chunks.push(out);
    }
    chunks
}

/// Viewer-side reassembly state for `RCVC` transport chunks. Chunks arrive in
/// order over the reliable/ordered data channel; we accumulate payloads for the
/// current `frame_id` and emit the complete `RCV1` frame once the final chunk
/// (index == count-1) lands. A frame_id change resets the buffer so a dropped
/// final chunk can't wedge the stream forever.
#[derive(Default)]
struct VideoReassembly {
    frame_id: u32,
    expected: u16,
    buf: Vec<u8>,
    next_index: u16,
}

/// Parse one `RCVC` chunk and, if it completes a frame, return the reassembled
/// `RCV1` frame bytes. Malformed or out-of-sequence chunks are dropped (the
/// stream self-heals on the next keyframe/frame boundary).
fn reassemble_video_chunk(chunk: &[u8], state: &mut VideoReassembly) -> Option<Vec<u8>> {
    // Header: ["RCVC"][u32 frame_id][u16 index][u16 count][u32 len][payload]
    if chunk.len() < 16 || &chunk[0..4] != b"RCVC" {
        return None;
    }
    let frame_id = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
    let index = u16::from_le_bytes([chunk[8], chunk[9]]);
    let count = u16::from_le_bytes([chunk[10], chunk[11]]);
    let len = u32::from_le_bytes([chunk[12], chunk[13], chunk[14], chunk[15]]) as usize;
    if count == 0 || chunk.len() < 16 + len {
        return None;
    }
    let payload = &chunk[16..16 + len];

    // Start of a new frame (or resync): reset unless this continues the current.
    if index == 0 || frame_id != state.frame_id {
        if index != 0 {
            // Missed the start of this frame; wait for the next frame's index 0.
            return None;
        }
        state.frame_id = frame_id;
        state.expected = count;
        state.buf = Vec::with_capacity(len * count as usize);
        state.next_index = 0;
    }

    // Enforce in-order continuity; drop the partial frame on any gap.
    if index != state.next_index || frame_id != state.frame_id {
        state.buf.clear();
        state.next_index = 0;
        state.expected = 0;
        return None;
    }

    state.buf.extend_from_slice(payload);
    state.next_index = state.next_index.wrapping_add(1);

    if state.next_index == state.expected {
        let frame = std::mem::take(&mut state.buf);
        state.expected = 0;
        state.next_index = 0;
        return Some(frame);
    }
    None
}

/// Pick a JPEG quality + inter-frame delay (ms) from the measured RTT.
///
/// Higher RTT => lower quality and lower frame rate, trading fidelity for
/// responsiveness and bandwidth. Tuned around the project's existing 100ms
/// throttle threshold (`remote-core::metrics`). Returns `(quality, frame_delay_ms)`.
fn adaptive_params(rtt_ms: usize) -> (u8, u64) {
    match rtt_ms {
        0..=40 => (80, 16),   // great link: high quality, ~60 FPS cap
        41..=100 => (70, 33), // normal: ~30 FPS
        101..=200 => (55, 50), // congested: ~20 FPS
        _ => (40, 100),        // poor: ~10 FPS, low quality
    }
}

/// Fallback animated test pattern used when native DXGI capture is unavailable
/// (e.g. WSL/Linux builds). Encodes synthetic BGRA frames through the same
/// H.264 encoder so the wire format matches the real path, keeping the viewer
/// pipeline exercisable without a real desktop capture backend.
fn run_mock_capture(
    frame_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    switch_rx: std::sync::mpsc::Receiver<u32>,
) {
    use screen_capture::{Frame, PixelFormat};
    let (w, h): (u32, u32) = (320, 180);
    let mut encoder = match video::h264::H264Encoder::new() {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("Mock H264 encoder init failed: {}", e);
            return;
        }
    };
    set_current_codec(&video::VideoEncoder::codec_name(&encoder));
    CURRENT_RESOLUTION.store(((w as usize) << 16) | h as usize, Ordering::Relaxed);
    let mut x_shift: u8 = 0;
    loop {
        // Drain any switch requests so the channel doesn't back up.
        while switch_rx.try_recv().is_ok() {}

        // Build a synthetic BGRA test pattern.
        let mut data = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                data[i] = y as u8; // B
                data[i + 1] = 100; // G
                data[i + 2] = x_shift.wrapping_add(x as u8); // R
                data[i + 3] = 255; // A
            }
        }
        x_shift = x_shift.wrapping_add(5);

        let frame = Frame {
            data,
            width: w,
            height: h,
            pixel_format: PixelFormat::Bgra8,
            timestamp_ms: now_micros() / 1000,
            monitor_id: 0,
        };

        let enc_start = std::time::Instant::now();
        if let Ok(encoded) = video::VideoEncoder::encode(&mut encoder, &frame) {
            set_current_codec(&video::VideoEncoder::codec_name(&encoder));
            if !encoded.data.is_empty() {
                ENCODE_LATENCY_US.store(
                    enc_start.elapsed().as_micros() as usize,
                    Ordering::Relaxed,
                );
                let wire = frame_h264(&encoded.data, encoded.is_keyframe);
                if frame_tx.blocking_send(wire).is_err() {
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(33));
    }
}

/// Identity of a connecting viewer, displayed to the host for approval.
#[derive(Clone, Debug, serde::Serialize)]
struct ClientIdentity {
    name: String,
    device_id: String,
    platform: String,
    address: Option<String>,
    /// Full Ed25519 public key (64 hex chars) verified from the signed offer.
    public_key: String,
    /// True when the SDP offer carried a valid Ed25519 signature bound to the
    /// session, device ID and timestamp.
    verified: bool,
}

struct PendingOffer {
    session_id: String,
    sdp: String,
    client: ClientIdentity,
}

/// A device the host explicitly chose to remember ("Remember this device").
/// Auto-accept only applies to devices in this list.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct TrustedDevice {
    device_id: String,
    name: String,
    platform: String,
    public_key: String,
    added_at: i64,
}

struct AppSession {
    webrtc: tokio::sync::RwLock<Option<std::sync::Arc<webrtc_lib::transport::WebRtcTransport>>>,
    pending_offer: tokio::sync::RwLock<Option<PendingOffer>>,
    pending_ice: tokio::sync::RwLock<Vec<webrtc::ice_transport::ice_candidate::RTCIceCandidateInit>>,
    /// Identity of the viewer in the current/starting session.
    active_client: tokio::sync::RwLock<Option<ClientIdentity>>,
    auto_accept: tokio::sync::RwLock<bool>,
    /// Granted permissions for the active session. Enforced host-side.
    permissions: tokio::sync::RwLock<Permissions>,
    active_session_id: tokio::sync::RwLock<Option<String>>,
    active_since: tokio::sync::RwLock<Option<std::time::Instant>>,
    disconnected_since: tokio::sync::RwLock<Option<std::time::Instant>>,
    /// Last observed WebRTC connection state (connected/reconnecting/failed/ended).
    connection_state: tokio::sync::RwLock<String>,
    /// Viewer-side: full public key of the host we intend to connect to, from
    /// the hosts list, used to authenticate the signed SDP answer.
    expected_host_key: tokio::sync::RwLock<Option<String>>,
    /// Recently seen auth-proof nonces for replay protection.
    seen_nonces: tokio::sync::Mutex<HashMap<String, i64>>,
    /// Viewer-side pending file upload acknowledgments, keyed by file_id.
    file_acks: tokio::sync::Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<FileAck>>>,
    trusted_devices: tokio::sync::RwLock<HashMap<String, TrustedDevice>>,
    data_dir: std::path::PathBuf,
}

fn default_session_permissions() -> Permissions {
    Permissions {
        screen: true,
        mouse: true,
        keyboard: true,
        clipboard: true,
        files: true,
        audio: true,
        terminal: false,
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn make_auth_proof(
    identity: &remote_core::security::Identity,
    kind: &str,
    session_id: &str,
    name: &str,
    platform: &str,
) -> AuthProof {
    let mut proof = AuthProof {
        session_id: session_id.to_string(),
        device_id: identity.short_device_id(),
        public_key: identity.public_key_hex(),
        name: name.to_string(),
        platform: platform.to_string(),
        timestamp: now_unix(),
        nonce: remote_core::security::random_nonce_hex(),
        signature: String::new(),
    };
    let canonical = proof.canonical_message(kind);
    proof.signature = identity.sign_hex(&canonical);
    proof
}

fn validate_auth_proof(
    proof: &AuthProof,
    kind: &str,
    expected_session: &str,
    expected_public_key: Option<&str>,
) -> Result<(), String> {
    if proof.session_id != expected_session {
        return Err("authentication proof is for a different session".into());
    }
    if let Some(expected) = expected_public_key {
        if !expected.trim().is_empty() && !proof.public_key.eq_ignore_ascii_case(expected.trim()) {
            return Err("public key does not match expected device".into());
        }
    }
    let derived_id = remote_core::security::short_device_id_from_hex(&proof.public_key);
    if derived_id.is_empty() || !proof.device_id.eq_ignore_ascii_case(&derived_id) {
        return Err("device ID does not match the public key".into());
    }
    let skew = now_unix() - proof.timestamp;
    if skew.abs() > 300 {
        return Err("authentication proof is stale or from the future".into());
    }
    if proof.nonce.trim().len() < 16 {
        return Err("authentication nonce is missing".into());
    }
    let canonical = proof.canonical_message(kind);
    if !remote_core::security::verify_hex(&proof.public_key, &canonical, &proof.signature) {
        return Err("invalid Ed25519 signature".into());
    }
    Ok(())
}

/// Validate a viewer's signed offer and record its nonce so the exact proof
/// cannot be replayed. Returns the verified client identity for the host UI.
async fn verify_and_track_offer(
    session: &AppSession,
    session_id: &str,
    proof: &AuthProof,
    address: Option<String>,
) -> Result<ClientIdentity, String> {
    validate_auth_proof(proof, "offer", session_id, None)?;
    {
        let mut seen = session.seen_nonces.lock().await;
        let cutoff = now_unix() - 1200;
        seen.retain(|_, ts| *ts >= cutoff);
        if seen.contains_key(&proof.nonce) {
            return Err("replayed authentication proof".into());
        }
        seen.insert(proof.nonce.clone(), proof.timestamp);
    }
    let device_id = remote_core::security::short_device_id_from_hex(&proof.public_key);
    Ok(ClientIdentity {
        name: if proof.name.trim().is_empty() {
            "Unknown PC".to_string()
        } else {
            proof.name.trim().to_string()
        },
        device_id,
        platform: if proof.platform.trim().is_empty() {
            "Unknown".to_string()
        } else {
            proof.platform.trim().to_string()
        },
        address: address.filter(|a| !a.trim().is_empty()),
        public_key: proof.public_key.clone(),
        verified: true,
    })
}

fn load_trusted_devices(data_dir: &std::path::Path) -> HashMap<String, TrustedDevice> {
    let path = data_dir.join("trusted_devices.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Vec<TrustedDevice>>(&text) {
            Ok(list) => list
                .into_iter()
                .map(|d| (d.public_key.to_uppercase(), d))
                .collect(),
            Err(e) => {
                warn!("Ignoring invalid trusted_devices.json: {}", e);
                HashMap::new()
            }
        },
        Err(_) => HashMap::new(),
    }
}

fn save_trusted_devices(data_dir: &std::path::Path, devices: &HashMap<String, TrustedDevice>) {
    let path = data_dir.join("trusted_devices.json");
    let list: Vec<&TrustedDevice> = devices.values().collect();
    match serde_json::to_string_pretty(&list) {
        Ok(text) => {
            if let Err(e) = std::fs::write(&path, text) {
                error!("Failed to save trusted devices: {}", e);
            }
        }
        Err(e) => error!("Failed to serialize trusted devices: {}", e),
    }
}

fn format_duration(seconds: u64) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if h > 0 {
        format!("{:02}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

/// Human-readable machine name shown to remote peers.
fn local_device_name() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME", "NAME"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "Unknown PC".to_string()
}

/// Friendly OS label shown alongside a device.
fn local_platform() -> String {
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    }
    .to_string()
}

/// Short, human-friendly device ID derived from the full public key
/// (e.g. "0039-2A6B"). The full Ed25519 public key remains the long-term
/// cryptographic identity; this is the shareable/discovery handle.
fn short_device_id(public_key_hex: &str) -> String {
    remote_core::security::short_device_id_from_hex(public_key_hex)
}

/// Normalize any device ID (new short form or legacy 64-char hex key) for UI.
fn display_device_id(device_id: &str) -> String {
    if device_id.len() > 16 {
        short_device_id(device_id)
    } else {
        device_id.to_string()
    }
}

/// Signaling client state. Managed synchronously at startup (as `None`) so
/// commands never hit Tauri's "state not managed" panic if invoked before the
/// background WebSocket connect finishes. The connect task fills in the client.
type SignalingState = std::sync::Arc<tokio::sync::RwLock<Option<networking::signaling::SignalingClient>>>;

#[tauri::command]
async fn get_devices(client: tauri::State<'_, SignalingState>) -> Result<Vec<serde_json::Value>, String> {
    let guard = client.read().await;
    if let Some(c) = guard.as_ref() {
        c.request_hosts_update().await;
        // Give it a tiny bit of time to fetch
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let hosts = c.hosts.read().await;
        let mut devices = Vec::new();
        for host in hosts.iter() {
            let display_id = display_device_id(&host.device_id);
            let name = host
                .name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| format!("Host-{}", display_id));
            devices.push(serde_json::json!({
                "id": host.device_id, // raw signaling key used for connect_to_device
                "display_id": display_id,
                "session_id": host.session_id,
                "name": name,
                "platform": host.platform,
                "public_key": host.public_key,
                "status": "online",
                "last_seen": "Active now"
            }));
        }
        Ok(devices)
    } else {
        Ok(vec![])
    }
}

#[tauri::command]
async fn get_diagnostics() -> Result<serde_json::Value, String> {
    // Viewers receive the host's capture/encode/network snapshot over the data
    // channel, so their HUD can show the real end-to-end pipeline instead of
    // local zeroes. Ignore snapshots older than a few seconds.
    let remote = REMOTE_STATS.lock().ok().and_then(|guard| {
        guard.as_ref().and_then(|(received, stats)| {
            if received.elapsed() < std::time::Duration::from_secs(5) {
                Some(stats.clone())
            } else {
                None
            }
        })
    });

    let bitrate_kbps = remote
        .as_ref()
        .map(|s| s.bitrate_kbps as usize)
        .unwrap_or_else(|| CURRENT_BITRATE.load(Ordering::Relaxed));
    let latency_ms = remote
        .as_ref()
        .map(|s| s.rtt_ms as usize)
        .unwrap_or_else(|| CURRENT_LATENCY.load(Ordering::Relaxed));
    let fps = remote
        .as_ref()
        .map(|s| s.fps as usize)
        .unwrap_or_else(|| CURRENT_FPS.load(Ordering::Relaxed));

    let encode_us = remote
        .as_ref()
        .map(|s| s.encode_us as usize)
        .unwrap_or_else(|| ENCODE_LATENCY_US.load(Ordering::Relaxed));
    let capture_us = remote
        .as_ref()
        .map(|s| s.capture_us as usize)
        .unwrap_or_else(|| CAPTURE_LATENCY_US.load(Ordering::Relaxed));
    let decode_us = DECODE_LATENCY_US.load(Ordering::Relaxed);
    let jitter_ms = remote
        .as_ref()
        .map(|s| s.jitter_ms as usize)
        .unwrap_or_else(|| RTT_JITTER_MS.load(Ordering::Relaxed));
    let res = CURRENT_RESOLUTION.load(Ordering::Relaxed);
    let (local_w, local_h) = ((res >> 16) & 0xFFFF, res & 0xFFFF);
    let (w, h) = remote
        .as_ref()
        .map(|s| (s.width as usize, s.height as usize))
        .unwrap_or((local_w, local_h));
    let resolution = if w > 0 && h > 0 {
        format!("{}x{}", w, h)
    } else {
        "—".to_string()
    };
    let codec = remote
        .as_ref()
        .map(|s| s.codec.clone())
        .unwrap_or_else(current_codec_label);

    let fmt_us = |us: usize| -> String {
        if us == 0 { "—".to_string() } else { format!("{:.1}ms", us as f64 / 1000.0) }
    };

    Ok(serde_json::json!({
        "fps": fps, // measured frames/sec (host telemetry on the viewer)
        "bitrate": format!("{:.2} Mbps", bitrate_kbps as f64 / 1000.0),
        "rtt": format!("{}ms", latency_ms),
        // SCTP DataChannels are reliable (retransmitted), so there is no
        // application-visible packet loss to report.
        "packet_loss": "0% (reliable)",
        "jitter": format!("{}ms", jitter_ms),
        "capture_latency": fmt_us(capture_us),
        "encode_latency": fmt_us(encode_us),
        "decode_latency": fmt_us(decode_us),
        "resolution": resolution,
        "codec": codec,
        "network": "WebRTC P2P (DataChannel)",
        // Legacy field kept for the top status pill.
        "latency": format!("{}ms", latency_ms)
    }))
}

/// Viewer -> host: report measured WebCodecs decode latency (microseconds) so
/// the diagnostics HUD can show a real end-to-end picture.
#[tauri::command]
fn report_decode_latency(micros: u32) -> Result<(), String> {
    DECODE_LATENCY_US.store(micros as usize, Ordering::Relaxed);
    Ok(())
}

#[tauri::command]
async fn connect_to_device(
    id: String, 
    client: tauri::State<'_, SignalingState>,
    session: tauri::State<'_, AppSession>,
    identity: tauri::State<'_, remote_core::security::Identity>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    info!("Connecting to device: {}", display_device_id(&id));
    if session.active_client.read().await.is_some() || session.pending_offer.read().await.is_some() {
        return Err("Finish the incoming request or disconnect the current viewer first.".into());
    }
    let c = client.read().await.clone().ok_or("No signaling client")?;
    let c = &c;
    
    // Find session_id and expected host public key from id (device_id).
    let hosts = c.hosts.read().await;
    let target = hosts.iter().find(|h| h.device_id == id).ok_or("Host not found")?.clone();
    let session_id = target.session_id;
    drop(hosts);

    info!("Found session {} for device {}", session_id, display_device_id(&id));

    let viewer_name = local_device_name();
    let viewer_platform = local_platform();
    let viewer_device_id = identity.short_device_id();
    let viewer_public_key = identity.public_key_hex();
    let viewer = ViewerInfo {
        name: Some(viewer_name.clone()),
        device_id: Some(viewer_device_id),
        platform: Some(viewer_platform.clone()),
        address: None,
        public_key: Some(viewer_public_key),
    };

    // Reset viewer-side session state before starting the new handshake.
    // Invalidate any prior session's data loop / state watcher first.
    let session_gen = VIEWER_SESSION_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    clear_remote_stats();
    DECODE_LATENCY_US.store(0, Ordering::Relaxed);
    session.file_acks.lock().await.clear();
    *session.webrtc.write().await = None;
    *session.pending_ice.write().await = Vec::new();
    *session.active_session_id.write().await = Some(session_id.clone());
    *session.expected_host_key.write().await = target
        .public_key
        .clone()
        .filter(|k| !k.trim().is_empty());
    *session.permissions.write().await = default_session_permissions();
    *session.connection_state.write().await = "awaiting_answer".to_string();
    *session.disconnected_since.write().await = None;

    c.send_join_session(&session_id, &viewer).await;

    let (ice_tx, mut ice_rx) = tokio::sync::mpsc::channel::<webrtc::ice_transport::ice_candidate::RTCIceCandidateInit>(32);
    let (data_tx, mut data_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(128);
    let (video_tx, _) = tokio::sync::broadcast::channel::<Vec<u8>>(256);
    let (audio_tx, _) = tokio::sync::broadcast::channel::<Vec<u8>>(64);
    let (state_tx, mut state_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    
    let c_clone = c.clone();
    let sid = session_id.clone();
    
    let transport = webrtc_lib::transport::WebRtcTransport::new(
        false,
        ice_tx,
        data_tx,
        video_tx.clone(),
        audio_tx.clone(),
        state_tx,
    ).await.map_err(|e| e.to_string())?;
    let transport = std::sync::Arc::new(transport);
    *session.webrtc.write().await = Some(transport.clone());

    // Forward real WebRTC state changes to the UI and initiate ICE restart
    // renegotiation when connectivity drops.
    {
        let app_handle = app.clone();
        let signaling = c.clone();
        let restart_sid = session_id.clone();
        tokio::spawn(async move {
            let mut last_restart: Option<std::time::Instant> = None;
            while let Some(state_name) = state_rx.recv().await {
                if session_gen != VIEWER_SESSION_GEN.load(Ordering::Relaxed) {
                    break;
                }
                let st = app_handle.state::<AppSession>();
                *st.connection_state.write().await = state_name.clone();
                let _ = app_handle.emit_all(
                    "connection_state_changed",
                    serde_json::json!({ "state": state_name }),
                );

                let should_restart = state_name == "failed" || state_name == "reconnecting";
                if should_restart {
                    let can_retry = last_restart
                        .map(|t| t.elapsed() >= std::time::Duration::from_secs(5))
                        .unwrap_or(true);
                    if can_retry {
                        last_restart = Some(std::time::Instant::now());
                        if let Some(transport) = st.webrtc.read().await.clone() {
                            let options = webrtc::peer_connection::offer_answer_options::RTCOfferOptions {
                                ice_restart: true,
                                ..Default::default()
                            };
                            match transport.peer_connection.create_offer(Some(options)).await {
                                Ok(offer) => {
                                    if let Err(e) = transport
                                        .peer_connection
                                        .set_local_description(offer.clone())
                                        .await
                                    {
                                        warn!("ICE restart set_local_description failed: {}", e);
                                        continue;
                                    }
                                    let identity = app_handle.state::<remote_core::security::Identity>();
                                    let proof = make_auth_proof(
                                        identity.inner(),
                                        "offer",
                                        &restart_sid,
                                        &local_device_name(),
                                        &local_platform(),
                                    );
                                    let viewer = ViewerInfo {
                                        name: Some(local_device_name()),
                                        device_id: Some(identity.short_device_id()),
                                        platform: Some(local_platform()),
                                        address: None,
                                        public_key: Some(identity.public_key_hex()),
                                    };
                                    signaling
                                        .send_sdp_offer(&restart_sid, &offer.sdp, &viewer, Some(&proof))
                                        .await;
                                    info!("Sent ICE restart offer for session {}", restart_sid);
                                }
                                Err(e) => warn!("ICE restart create_offer failed: {}", e),
                            }
                        }
                    }
                }
            }
        });
    }
    
    // Client Data Loop
    let dc = transport.data_channel.clone();
    let app_for_data = app.clone();
    tokio::spawn(async move {
        let mut clip = remote_core::clipboard::ClipboardManager::new();
        let mut last_text = clip.get_text().unwrap_or_default();
        loop {
            if session_gen != VIEWER_SESSION_GEN.load(Ordering::Relaxed) {
                break;
            }
            tokio::select! {
                maybe = data_rx.recv() => {
                    let Some(bytes) = maybe else {
                        end_viewer_session(&app_for_data, session_gen, "data channel closed").await;
                        break;
                    };
                    if bytes.is_empty() {
                        end_viewer_session(&app_for_data, session_gen, "host closed data channel").await;
                        break;
                    }
                    if let Ok(packet) = bincode::deserialize::<DataPacket>(&bytes) {
                        match packet {
                            DataPacket::Clipboard(text) => {
                                clip.set_text(&text);
                                last_text = text;
                            }
                            DataPacket::Ping { nonce, ts_micros } => {
                                // Echo immediately so the host can compute RTT.
                                if let Some(channel) = &dc {
                                    let pong = DataPacket::Pong { nonce, ts_micros };
                                    if let Ok(bytes) = bincode::serialize(&pong) {
                                        let _ = channel.send(&bytes.into()).await;
                                    }
                                }
                            }
                            DataPacket::Stats(stats) => {
                                if let Ok(mut remote) = REMOTE_STATS.lock() {
                                    *remote = Some((std::time::Instant::now(), stats));
                                }
                            }
                            DataPacket::Disconnect => {
                                info!("Viewer received Disconnect from host; ending session.");
                                end_viewer_session(&app_for_data, session_gen, "host disconnect").await;
                                break;
                            }
                            DataPacket::MonitorList { monitors } => {
                                let _ = app_for_data.emit_all(
                                    "monitors_changed",
                                    serde_json::json!({ "monitors": monitors }),
                                );
                            }
                            DataPacket::FileAccepted { file_id } => {
                                resolve_file_ack(&app_for_data, &file_id, FileAck::Accepted).await;
                            }
                            DataPacket::FileRejected { file_id, reason } => {
                                resolve_file_ack(&app_for_data, &file_id, FileAck::Rejected(reason)).await;
                            }
                            DataPacket::FileCompleteAck { file_id } => {
                                resolve_file_ack(&app_for_data, &file_id, FileAck::Complete).await;
                            }
                            DataPacket::FileFailed { file_id, reason } => {
                                resolve_file_ack(&app_for_data, &file_id, FileAck::Failed(reason)).await;
                            }
                            _ => { info!("Client received packet: {:?}", packet); }
                        }
                    }
                }
                _ = tokio::time::sleep(tokio::time::Duration::from_secs(1)) => {
                    if let Some(text) = clip.get_text() {
                        if text != last_text {
                            last_text = text.clone();
                            if let Some(channel) = &dc {
                                let packet = DataPacket::Clipboard(text);
                                if let Ok(bytes) = bincode::serialize(&packet) {
                                    let _ = channel.send(&bytes.into()).await;
                                }
                            }
                        }
                    }
                }
            }
        }
    });
    
    // Spawn the H.264 binary loopback server for the viewer.
    //
    // The data channel delivers already-framed access units
    // (`[u8 flags][u32 len][payload]`, see `frame_h264`). We relay those raw
    // bytes over a single long-lived HTTP response; the frontend reads the body
    // as a stream and feeds each access unit to a WebCodecs VideoDecoder.
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
    let local_addr = listener.local_addr().map_err(|e| e.to_string())?;
    let stream_url = format!("http://{}/stream", local_addr);
    
    tokio::spawn(async move {
        loop {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut rx = video_tx.subscribe();
                tokio::spawn(async move {
                    // Read + discard the HTTP request line/headers.
                    let mut buf = [0; 1024];
                    let _ = socket.read(&mut buf).await;

                    // application/octet-stream: a continuous binary body of
                    // length-prefixed H.264 access units.
                    let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                    if socket.write_all(headers.as_bytes()).await.is_err() {
                        return;
                    }

                    // Per-connection reassembly state for `RCVC` chunks.
                    let mut pending = VideoReassembly::default();
                    loop {
                        let chunk = match rx.recv().await {
                            Ok(chunk) => chunk,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                pending = VideoReassembly::default();
                                continue;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        };
                        // Reassemble transport chunks (`RCVC`) back into the
                        // original `RCV1` frame before relaying to the frontend,
                        // which only understands the `RCV1` framing. Chunks for a
                        // frame arrive in order over the ordered/reliable channel.
                        BYTES_RECEIVED.fetch_add(chunk.len(), Ordering::Relaxed);
                        if let Some(frame) = reassemble_video_chunk(&chunk, &mut pending) {
                            if socket.write_all(&frame).await.is_err() {
                                break;
                            }
                        }
                    }
                });
            }
        }
    });

    // Spawn the audio PCM loopback server for the viewer.
    //
    // The audio channel delivers raw interleaved stereo f32 LE PCM samples
    // (48kHz, see the host audio loop). We relay them over a long-lived HTTP
    // response; the frontend reads the body as a stream and plays it via the
    // Web Audio API.
    let audio_listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
    let audio_addr = audio_listener.local_addr().map_err(|e| e.to_string())?;
    let audio_url = format!("http://{}/audio", audio_addr);

    tokio::spawn(async move {
        loop {
            if let Ok((mut socket, _)) = audio_listener.accept().await {
                let mut rx = audio_tx.subscribe();
                tokio::spawn(async move {
                    let mut buf = [0; 1024];
                    let _ = socket.read(&mut buf).await;
                    let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                    if socket.write_all(headers.as_bytes()).await.is_err() {
                        return;
                    }
                    while let Ok(chunk) = rx.recv().await {
                        if socket.write_all(&chunk).await.is_err() {
                            break;
                        }
                        BYTES_RECEIVED.fetch_add(chunk.len(), Ordering::Relaxed);
                    }
                });
            }
        }
    });

    // First offer carries a signed viewer identity proof.
    let proof = make_auth_proof(
        identity.inner(),
        "offer",
        &session_id,
        &viewer_name,
        &viewer_platform,
    );
    if let Ok(offer) = transport.peer_connection.create_offer(None).await {
        if let Ok(_) = transport.peer_connection.set_local_description(offer.clone()).await {
            c.send_sdp_offer(&session_id, &offer.sdp, &viewer, Some(&proof)).await;
            // set_local_description can emit candidates immediately. Queue the
            // offer first so the host cannot clear these as stale candidates.
            tokio::spawn(async move {
                while let Some(candidate) = ice_rx.recv().await {
                    c_clone.send_ice_candidate(&sid, &candidate.candidate, candidate.sdp_mid, candidate.sdp_mline_index).await;
                }
            });
            return Ok(serde_json::json!({ "video": stream_url, "audio": audio_url }));
        }
    }
    *session.webrtc.write().await = None;
    *session.active_session_id.write().await = None;
    Err("Failed to create offer".into())
}

#[tauri::command]
async fn send_file(
    filename: String,
    data: Vec<u8>,
    session: tauri::State<'_, AppSession>,
) -> Result<(), String> {
    use std::sync::Arc;
    // Snapshot the data channel so we don't hold the session lock while sending.
    let dc = {
        let guard = session.webrtc.read().await;
        let transport = guard.as_ref().ok_or("No active session")?;
        transport.data_channel.clone().ok_or("No data channel")?
    };

    let file_id = format!("{}-{}", now_micros(), filename.len());
    let size = data.len() as u64;
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::unbounded_channel::<FileAck>();
    session.file_acks.lock().await.insert(file_id.clone(), ack_tx);

    let result: Result<(), String> = async {
        // Offer and wait for the host to accept before pushing any chunks.
        let offer = DataPacket::FileOffer {
            file_id: file_id.clone(),
            filename: filename.clone(),
            size,
        };
        let bytes = bincode::serialize(&offer).map_err(|e| e.to_string())?;
        dc.send(&bytes.into()).await.map_err(|e| e.to_string())?;

        match tokio::time::timeout(std::time::Duration::from_secs(10), ack_rx.recv()).await {
            Ok(Some(FileAck::Accepted)) => {}
            Ok(Some(FileAck::Rejected(reason))) => {
                return Err(format!("Host rejected file '{}': {}", filename, reason));
            }
            Ok(Some(FileAck::Failed(reason))) => {
                return Err(format!("Host failed to receive '{}': {}", filename, reason));
            }
            Ok(Some(_)) => {
                return Err("Unexpected response while waiting for host to accept file".to_string());
            }
            Ok(None) => {
                return Err("Session closed while waiting for the host to accept the file".to_string());
            }
            Err(_) => return Err("Timed out waiting for the host to accept the file".to_string()),
        }

        // Chunks (16KB), each CRC32-checked, in sequence.
        const CHUNK: usize = 16 * 1024;
        let dc2: Arc<_> = dc.clone();
        for (seq, chunk) in data.chunks(CHUNK).enumerate() {
            // Stop early if the host reports a failure while chunks are in flight.
            while let Ok(ack) = ack_rx.try_recv() {
                match ack {
                    FileAck::Rejected(reason) | FileAck::Failed(reason) => {
                        return Err(format!("File transfer failed: {}", reason));
                    }
                    _ => {}
                }
            }
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(chunk);
            let checksum = hasher.finalize();
            let packet = DataPacket::FileChunk {
                file_id: file_id.clone(),
                seq: seq as u64,
                data: chunk.to_vec(),
                checksum,
            };
            let bytes = bincode::serialize(&packet).map_err(|e| e.to_string())?;
            dc2.send(&bytes.into())
                .await
                .map_err(|e| format!("Data channel closed during file transfer: {}", e))?;
        }

        // Complete and wait for the host's final acknowledgment.
        let complete = DataPacket::FileComplete { file_id: file_id.clone() };
        let bytes = bincode::serialize(&complete).map_err(|e| e.to_string())?;
        dc2.send(&bytes.into())
            .await
            .map_err(|e| format!("Data channel closed while finalizing file transfer: {}", e))?;

        match tokio::time::timeout(std::time::Duration::from_secs(30), ack_rx.recv()).await {
            Ok(Some(FileAck::Complete)) => {
                info!("File '{}' sent and acknowledged by host ({} bytes).", filename, size);
                Ok(())
            }
            Ok(Some(FileAck::Rejected(reason))) | Ok(Some(FileAck::Failed(reason))) => {
                Err(format!("Host failed to save '{}': {}", filename, reason))
            }
            Ok(Some(_)) => Err("Unexpected response while finalizing file transfer".to_string()),
            Ok(None) => Err("Session closed while the host was finalizing the file".to_string()),
            Err(_) => Err("Timed out waiting for the host to confirm the file transfer".to_string()),
        }
    }
    .await;

    session.file_acks.lock().await.remove(&file_id);
    result
}

#[tauri::command]
async fn set_codec(codec: String, session: tauri::State<'_, AppSession>) -> Result<(), String> {
    let packet = DataPacket::SetCodec { codec };
    let bytes = bincode::serialize(&packet).map_err(|e| e.to_string())?;
    if let Some(transport) = session.webrtc.read().await.as_ref() {
        if let Some(dc) = &transport.data_channel {
            let _ = dc.send(&bytes.into()).await;
        }
    }
    Ok(())
}

#[tauri::command]
async fn toggle_audio(muted: bool, session: tauri::State<'_, AppSession>) -> Result<(), String> {
    let packet = DataPacket::ToggleAudio { muted };
    let bytes = bincode::serialize(&packet).map_err(|e| e.to_string())?;
    if let Some(transport) = session.webrtc.read().await.as_ref() {
        if let Some(dc) = &transport.data_channel {
            let _ = dc.send(&bytes.into()).await;
        }
    }
    Ok(())
}

#[tauri::command]
async fn switch_monitor(index: u8, session: tauri::State<'_, AppSession>) -> Result<(), String> {    info!("Switching monitor to {}", index);
    let packet = DataPacket::SwitchMonitor(index);
    let bytes = bincode::serialize(&packet).map_err(|e| e.to_string())?;
    
    if let Some(transport) = session.webrtc.read().await.as_ref() {
        if let Some(dc) = &transport.data_channel {
            let _ = dc.send(&bytes.into()).await;
        }
    }
    Ok(())
}

#[tauri::command]
async fn request_monitors(session: tauri::State<'_, AppSession>) -> Result<(), String> {
    let packet = DataPacket::RequestMonitors;
    let bytes = bincode::serialize(&packet).map_err(|e| e.to_string())?;
    if let Some(transport) = session.webrtc.read().await.as_ref() {
        if let Some(dc) = &transport.data_channel {
            let _ = dc.send(&bytes.into()).await;
        }
    }
    Ok(())
}

/// Read the local OS clipboard text for the viewer's manual "sync clipboard"
/// action. Doing this in Rust avoids WebView2's navigator.clipboard permission
/// prompt and works even when the frontend has no user-activation gesture.
#[tauri::command]
fn read_local_clipboard() -> Result<String, String> {
    let mut clip = remote_core::clipboard::ClipboardManager::new();
    clip.get_text()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "Clipboard is empty or unavailable".to_string())
}

#[tauri::command]
async fn sync_clipboard(text: String, session: tauri::State<'_, AppSession>) -> Result<(), String> {
    if !session.permissions.read().await.clipboard {
        return Err("Clipboard permission was not granted for this session".into());
    }
    let packet = DataPacket::Clipboard(text);
    let bytes = bincode::serialize(&packet).map_err(|e| e.to_string())?;
    let dc = {
        let guard = session.webrtc.read().await;
        guard
            .as_ref()
            .and_then(|t| t.data_channel.clone())
            .ok_or("No active data channel")?
    };
    dc.send(&bytes.into()).await.map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn get_connection_state(session: tauri::State<'_, AppSession>) -> Result<String, String> {
    Ok(session.connection_state.read().await.clone())
}

#[tauri::command]
async fn get_trusted_devices(session: tauri::State<'_, AppSession>) -> Result<Vec<TrustedDevice>, String> {
    let map = session.trusted_devices.read().await;
    let mut list: Vec<TrustedDevice> = map.values().cloned().collect();
    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(list)
}

#[tauri::command]
async fn remove_trusted_device(public_key: String, session: tauri::State<'_, AppSession>) -> Result<(), String> {
    let mut map = session.trusted_devices.write().await;
    map.remove(&public_key.to_uppercase());
    save_trusted_devices(&session.data_dir, &map);
    Ok(())
}

#[tauri::command]
fn get_local_device_id(state: tauri::State<'_, remote_core::security::Identity>) -> String {
    state.short_device_id()
}

#[tauri::command]
async fn get_host_session_status(session: tauri::State<'_, AppSession>) -> Result<serde_json::Value, String> {
    let transport_opt = session.webrtc.read().await.clone();
    let mut is_dead = false;
    if let Some(transport) = transport_opt {
        use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
        let state = transport.peer_connection.ice_connection_state();
        let mut reconnecting = false;

        if state == RTCIceConnectionState::Failed || state == RTCIceConnectionState::Closed {
            is_dead = true;
            *session.disconnected_since.write().await = None;
        } else if state == RTCIceConnectionState::Disconnected {
            // Give a transient ICE disconnect a grace window to recover (the
            // viewer also attempts ICE restart) before tearing the session down.
            let mut since = session.disconnected_since.write().await;
            let start = *since.get_or_insert_with(std::time::Instant::now);
            if start.elapsed() > std::time::Duration::from_secs(15) {
                is_dead = true;
                *since = None;
            } else {
                reconnecting = true;
            }
        } else {
            *session.disconnected_since.write().await = None;
        }

        if !is_dead {
            let bitrate_kbps = CURRENT_BITRATE.load(Ordering::Relaxed);
            let latency_ms = CURRENT_LATENCY.load(Ordering::Relaxed);
            let client = session.active_client.read().await.clone();
            let active_since = *session.active_since.read().await;
            let duration = active_since
                .map(|t| format_duration(t.elapsed().as_secs()))
                .unwrap_or_else(|| "00:00".to_string());
            let fps = CURRENT_FPS.load(Ordering::Relaxed);
            let permissions = session.permissions.read().await.clone();
            
            return Ok(serde_json::json!({
                "state": "active",
                "reconnecting": reconnecting,
                "client_name": client.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| "Remote Viewer".to_string()),
                "client_device_id": client.as_ref().map(|c| c.device_id.clone()),
                "client_platform": client.as_ref().map(|c| c.platform.clone()),
                "client_address": client.as_ref().and_then(|c| c.address.clone()),
                "client_verified": client.as_ref().map(|c| c.verified).unwrap_or(false),
                "client_public_key": client.as_ref().map(|c| c.public_key.clone()),
                "permissions": permissions,
                "duration": duration,
                "network": if reconnecting { "Reconnecting…" } else { "WebRTC P2P" },
                "fps": fps,
                "bitrate": format!("{:.2} Mbps", bitrate_kbps as f64 / 1000.0),
                "latency": format!("{}ms", latency_ms)
            }));
        }
    }
    
    if is_dead {
        cleanup_host_session(session.inner()).await;
    }
    
    if let Some(pending) = session.pending_offer.read().await.as_ref() {
        return Ok(serde_json::json!({
            "state": "awaiting_approval",
            "client_name": pending.client.name.clone(),
            "client_device_id": pending.client.device_id.clone(),
            "client_platform": pending.client.platform.clone(),
            "client_address": pending.client.address.clone(),
            "client_verified": pending.client.verified,
            "client_public_key": pending.client.public_key.clone()
        }));
    }

    Ok(serde_json::json!({
        "state": "idle"
    }))
}


#[tauri::command]
async fn toggle_auto_accept(enabled: bool, session: tauri::State<'_, AppSession>) -> Result<(), String> {
    *session.auto_accept.write().await = enabled;
    Ok(())
}

#[tauri::command]
async fn get_auto_accept(session: tauri::State<'_, AppSession>) -> Result<bool, String> {
    Ok(*session.auto_accept.read().await)
}

#[tauri::command]
async fn approve_connection(
    allowed: bool, 
    permissions: Option<Permissions>,
    remember: Option<bool>,
    session: tauri::State<'_, AppSession>,
    client: tauri::State<'_, SignalingState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    info!("Host connection approval: {}", allowed);
    if !allowed {
        let pending = session.pending_offer.write().await.take();
        if let Some(offer) = pending {
            if let Some(c) = client.read().await.clone() {
                c.send_session_rejected(&offer.session_id, Some("Connection request was rejected by the host"))
                    .await;
            }
        }
        session.pending_ice.write().await.clear();
        return Ok(());
    }

    let offer_data = session.pending_offer.write().await.take();
    if let Some(offer) = offer_data {
        let c = client.read().await.clone().ok_or("No signaling client")?;
        let granted = permissions.unwrap_or_else(default_session_permissions);
        if remember.unwrap_or(false) {
            let key = offer.client.public_key.to_uppercase();
            let record = TrustedDevice {
                device_id: offer.client.device_id.clone(),
                name: offer.client.name.clone(),
                platform: offer.client.platform.clone(),
                public_key: key.clone(),
                added_at: now_unix(),
            };
            let mut map = session.trusted_devices.write().await;
            map.insert(key, record);
            save_trusted_devices(&session.data_dir, &map);
        }
        process_offer_internal(
            session.inner(),
            c,
            offer.session_id,
            offer.sdp,
            Some(offer.client),
            granted,
            app,
        )
        .await?;
    }
    
    Ok(())
}

async fn process_offer_internal(
    session: &AppSession,
    c: networking::signaling::SignalingClient,
    session_id: String,
    sdp: String,
    client: Option<ClientIdentity>,
    permissions: Permissions,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
        // Stop any prior session's capture thread and release its DXGI
        // duplication before starting a new one. Without this, a reconnect
        // finds the duplication still held and falls back to the mock gradient.
        let my_gen = CAPTURE_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
        clear_remote_stats();
        AUDIO_MUTED.store(false, Ordering::Relaxed);
        ENCODE_LATENCY_US.store(0, Ordering::Relaxed);
        CAPTURE_LATENCY_US.store(0, Ordering::Relaxed);
        RTT_JITTER_MS.store(0, Ordering::Relaxed);
        *session.active_client.write().await = client;
        *session.permissions.write().await = permissions.clone();
        *session.active_session_id.write().await = Some(session_id.clone());
        *session.active_since.write().await = Some(std::time::Instant::now());
        *session.disconnected_since.write().await = None;
        *session.connection_state.write().await = "connected".to_string();
        *session.expected_host_key.write().await = None;
        if let Some(old) = session.webrtc.write().await.take() {
            let _ = old.peer_connection.close().await;
        }
        // Give the old blocking capture thread a moment to observe the
        // generation change and release DXGI.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let (ice_tx, mut ice_rx) = tokio::sync::mpsc::channel::<webrtc::ice_transport::ice_candidate::RTCIceCandidateInit>(32);
        let (data_tx, mut data_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(128);
        let (video_tx, _) = tokio::sync::broadcast::channel::<Vec<u8>>(16);
        let (audio_tx, _) = tokio::sync::broadcast::channel::<Vec<u8>>(64);
        let (state_tx, mut state_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        {
            let app_state = app_handle.clone();
            tokio::spawn(async move {
                while let Some(state_name) = state_rx.recv().await {
                    let st = app_state.state::<AppSession>();
                    *st.connection_state.write().await = state_name.clone();
                    let _ = app_state.emit_all(
                        "connection_state_changed",
                        serde_json::json!({ "state": state_name }),
                    );
                }
            });
        }
        
        let c_clone = c.clone();
        let sid = session_id.clone();
        
        if let Ok(transport) = webrtc_lib::transport::WebRtcTransport::new(
            true,
            ice_tx,
            data_tx,
            video_tx,
            audio_tx,
            state_tx,
        )
        .await
        {
            // Permission enforcement: do not even start screen/audio streaming
            // when the host did not grant those capabilities.
            let vc = if permissions.screen { transport.video_channel.clone() } else { None };
            let ac = if permissions.audio { transport.audio_channel.clone() } else { None };
            let data_permissions = permissions.clone();

            // Channel used to forward monitor-switch requests from the data loop
            // to the (blocking) capture loop. std::sync::mpsc so it can be polled
            // from the spawn_blocking capture thread without async.
            let (switch_tx, switch_rx) = std::sync::mpsc::channel::<u32>();

            // Host Data Loop (Injector & Clipboard)
            let dc = transport.data_channel.clone();
            let pc = transport.peer_connection.clone();
            tokio::spawn(async move {
                let injector = input::create_injector();
                let mut clip = remote_core::clipboard::ClipboardManager::new();
                let mut last_text = clip.get_text().unwrap_or_default();
                let mut ping_nonce: u64 = 0;

                // Incoming file uploads land in a `downloads` folder next to the
                // working directory, with path-traversal protection in the
                // FileReceiver.
                let downloads = std::env::current_dir()
                    .unwrap_or_else(|_| std::path::PathBuf::from("."))
                    .join("downloads");
                let _ = std::fs::create_dir_all(&downloads);
                let mut file_rx = remote_core::transfer::FileReceiver::new(downloads);
                let mut failed_files: HashSet<String> = HashSet::new();
                
                'host_data_loop: loop {
                    tokio::select! {
                        maybe = data_rx.recv() => {
                            let Some(bytes) = maybe else {
                                info!("Host data channel closed; ending data loop.");
                                CAPTURE_GENERATION.fetch_add(1, Ordering::Relaxed);
                                let _ = pc.close().await;
                                break 'host_data_loop;
                            };
                            if bytes.is_empty() {
                                info!("Host data channel closed by peer; ending session.");
                                CAPTURE_GENERATION.fetch_add(1, Ordering::Relaxed);
                                let _ = pc.close().await;
                                break 'host_data_loop;
                            }
                            if let Ok(packet) = bincode::deserialize::<DataPacket>(&bytes) {
                                match packet {
                                    DataPacket::Input(event) => {
                                        let allowed = match &event {
                                            input::InputEvent::MouseMove { .. }
                                            | input::InputEvent::MouseButton { .. }
                                            | input::InputEvent::Scroll { .. } => data_permissions.mouse,
                                            input::InputEvent::KeyPress { .. } => data_permissions.keyboard,
                                        };
                                        if allowed {
                                            let _ = injector.inject_event(&event);
                                        }
                                    }
                                    DataPacket::Clipboard(text) => {
                                        if data_permissions.clipboard {
                                            clip.set_text(&text);
                                            last_text = text;
                                        }
                                    }
                                    DataPacket::SwitchMonitor(index) => {
                                        if data_permissions.screen {
                                            info!("Host received SwitchMonitor({})", index);
                                            let _ = switch_tx.send(index as u32);
                                        }
                                    }
                                    DataPacket::Pong { ts_micros, .. } => {
                                        // Round-trip time = now - original send time.
                                        let rtt_us = now_micros().saturating_sub(ts_micros);
                                        let rtt_ms = (rtt_us / 1000) as usize;
                                        // Smooth with a simple EWMA to avoid jitter
                                        // whipsawing the adaptive controller.
                                        let prev = CURRENT_LATENCY.load(Ordering::Relaxed);
                                        let smoothed = (prev * 3 + rtt_ms) / 4;
                                        CURRENT_LATENCY.store(smoothed, Ordering::Relaxed);
                                        // Jitter: EWMA of the absolute RTT delta
                                        // (RFC3550-style interarrival jitter).
                                        let delta = rtt_ms.abs_diff(prev);
                                        let pj = RTT_JITTER_MS.load(Ordering::Relaxed);
                                        RTT_JITTER_MS.store((pj * 7 + delta) / 8, Ordering::Relaxed);
                                    }
                                    DataPacket::Disconnect => {
                                        info!("Host received Disconnect packet, closing session.");
                                        CAPTURE_GENERATION.fetch_add(1, Ordering::Relaxed);
                                        let _ = pc.close().await;
                                        break 'host_data_loop;
                                    }
                                    DataPacket::ToggleAudio { muted } => {
                                        if data_permissions.audio {
                                            info!("Host received ToggleAudio(muted={})", muted);
                                            AUDIO_MUTED.store(muted, Ordering::Relaxed);
                                        }
                                    }
                                    DataPacket::FileOffer { file_id, filename, size } => {
                                        let response = if !data_permissions.files {
                                            let _ = file_rx.cancel_transfer(&file_id);
                                            warn!("Rejected file offer '{}': Files permission is disabled.", filename);
                                            DataPacket::FileRejected {
                                                file_id: file_id.clone(),
                                                reason: "File transfers are not permitted by the host".to_string(),
                                            }
                                        } else {
                                            info!("File offer: {} ({} bytes)", filename, size);
                                            match file_rx.accept_offer(&file_id, &filename, size) {
                                                Ok(()) => DataPacket::FileAccepted { file_id: file_id.clone() },
                                                Err(e) => {
                                                    let reason = format_transfer_error(&e);
                                                    warn!("Rejected file offer '{}': {}", filename, reason);
                                                    DataPacket::FileRejected { file_id: file_id.clone(), reason }
                                                }
                                            }
                                        };
                                        if let Some(channel) = &dc {
                                            if let Ok(bytes) = bincode::serialize(&response) {
                                                let _ = channel.send(&bytes.into()).await;
                                            }
                                        }
                                    }
                                    DataPacket::FileChunk { file_id, seq, data, checksum } => {
                                        if !data_permissions.files || failed_files.contains(&file_id) {
                                            continue;
                                        }
                                        if let Err(e) = file_rx.receive_chunk(&file_id, seq, &data, checksum) {
                                            let reason = format_transfer_error(&e);
                                            error!("File chunk {} seq {} failed: {}", file_id, seq, reason);
                                            file_rx.cancel_transfer(&file_id);
                                            failed_files.insert(file_id.clone());
                                            if let Some(channel) = &dc {
                                                let packet = DataPacket::FileFailed { file_id, reason };
                                                if let Ok(bytes) = bincode::serialize(&packet) {
                                                    let _ = channel.send(&bytes.into()).await;
                                                }
                                            }
                                        }
                                    }
                                    DataPacket::FileComplete { file_id } => {
                                        if !data_permissions.files || failed_files.contains(&file_id) {
                                            continue;
                                        }
                                        match file_rx.complete_transfer(&file_id) {
                                            Ok(()) => {
                                                info!("File {} received successfully.", file_id);
                                                if let Some(channel) = &dc {
                                                    let packet = DataPacket::FileCompleteAck { file_id: file_id.clone() };
                                                    if let Ok(bytes) = bincode::serialize(&packet) {
                                                        let _ = channel.send(&bytes.into()).await;
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                let reason = format_transfer_error(&e);
                                                error!("File complete {} failed: {}", file_id, reason);
                                                file_rx.cancel_transfer(&file_id);
                                                failed_files.insert(file_id.clone());
                                                if let Some(channel) = &dc {
                                                    let packet = DataPacket::FileFailed { file_id, reason };
                                                    if let Ok(bytes) = bincode::serialize(&packet) {
                                                        let _ = channel.send(&bytes.into()).await;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    DataPacket::SetCodec { codec } => {
                                        if data_permissions.screen {
                                            let c = if codec == "mjpeg" { 1 } else { 0 };
                                            info!("Host received SetCodec({}) -> {}", codec, c);
                                            VIDEO_CODEC.store(c, Ordering::Relaxed);
                                        }
                                    }
                                    DataPacket::RequestMonitors => {
                                        if data_permissions.screen {
                                            if let Some(channel) = &dc {
                                                let monitors = list_local_monitors();
                                                let packet = DataPacket::MonitorList { monitors };
                                                if let Ok(bytes) = bincode::serialize(&packet) {
                                                    let _ = channel.send(&bytes.into()).await;
                                                }
                                            }
                                        }
                                    }
                                    DataPacket::MonitorList { .. } => { /* host does not expect this */ }
                                    DataPacket::Ping { .. } => { /* host doesn't expect pings */ }
                                    DataPacket::Stats(_) => { /* host does not expect stats */ }
                                    DataPacket::FileAccepted { .. }
                                    | DataPacket::FileRejected { .. }
                                    | DataPacket::FileCompleteAck { .. }
                                    | DataPacket::FileFailed { .. } => {
                                        /* viewer-only file transfer acknowledgments */
                                    }
                                }
                            }
                        }
                        _ = tokio::time::sleep(tokio::time::Duration::from_secs(1)) => {
                            // Send a latency probe and a full telemetry snapshot
                            // each tick so the viewer HUD reflects the real host
                            // capture/encode pipeline.
                            if let Some(channel) = &dc {
                                ping_nonce = ping_nonce.wrapping_add(1);
                                let ping = DataPacket::Ping { nonce: ping_nonce, ts_micros: now_micros() };
                                if let Ok(bytes) = bincode::serialize(&ping) {
                                    let _ = channel.send(&bytes.into()).await;
                                }
                                let stats = DataPacket::Stats(collect_session_stats());
                                if let Ok(bytes) = bincode::serialize(&stats) {
                                    let _ = channel.send(&bytes.into()).await;
                                }
                            }
                            if data_permissions.clipboard {
                                if let Some(text) = clip.get_text() {
                                    if text != last_text {
                                        last_text = text.clone();
                                        if let Some(channel) = &dc {
                                            let packet = DataPacket::Clipboard(text);
                                            if let Ok(bytes) = bincode::serialize(&packet) {
                                                let _ = channel.send(&bytes.into()).await;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            });
            
            // Host Video Capture Loop (real DXGI desktop capture -> JPEG).
            //
            // The DXGI capture object holds COM interface pointers that are not
            // safe to hold across .await points, so the capture + encode runs on a
            // dedicated blocking thread. Encoded JPEG frames are forwarded to an
            // async task over a std::sync::mpsc channel, which performs the actual
            // WebRTC data-channel send.
            if let Some(channel) = vc {
                // Async sender: receives finished frames and ships them in
                // sub-cap chunks so even large (1080p MJPEG / H.264 keyframe)
                // frames pass the SCTP per-message size limit.
                let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
                tokio::spawn(async move {
                    use webrtc::data_channel::data_channel_state::RTCDataChannelState;

                    // Wait for the data channel to actually reach `Open` before
                    // streaming. Capture starts on a fixed timer that races ICE/
                    // DTLS/SCTP setup, so the channel is frequently still
                    // `Connecting` for the first frames — sending then throws
                    // "DataChannel is not opened" and (previously) flooded the
                    // log while dropping every frame. We block here instead.
                    loop {
                        match channel.ready_state() {
                            RTCDataChannelState::Open => break,
                            RTCDataChannelState::Closed | RTCDataChannelState::Closing => {
                                tracing::warn!("Video channel closed before opening; sender exiting.");
                                return;
                            }
                            _ => {
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            }
                        }
                    }
                    tracing::info!("Video data channel open; starting frame delivery.");

                    let mut frame_id: u32 = 0;
                    let mut closed_logged = false;
                    while let Some(bytes) = frame_rx.recv().await {
                        // If the channel dropped mid-session, stop sending (and
                        // log once) rather than erroring on every chunk forever.
                        if channel.ready_state() != RTCDataChannelState::Open {
                            if !closed_logged {
                                tracing::warn!("Video channel no longer open; pausing frame delivery.");
                                closed_logged = true;
                            }
                            continue;
                        }

                        frame_id = frame_id.wrapping_add(1);
                        let chunks = chunk_video_frame(frame_id, &bytes);
                        let mut all_ok = true;
                        for chunk in &chunks {
                            match channel.send(&chunk.clone().into()).await {
                                Ok(_) => {
                                    BYTES_SENT.fetch_add(chunk.len(), Ordering::Relaxed);
                                }
                                Err(e) => {
                                    all_ok = false;
                                    if !closed_logged {
                                        tracing::error!(
                                            "video chunk send failed ({} bytes): {}",
                                            chunk.len(),
                                            e
                                        );
                                        closed_logged = true;
                                    }
                                    break;
                                }
                            }
                        }
                        if all_ok {
                            FRAMES_SENT.fetch_add(1, Ordering::Relaxed);
                        }
                        if frame_id <= 3 && all_ok {
                            tracing::info!(
                                "Sent video frame {} as {} chunk(s), {} bytes total.",
                                frame_id,
                                chunks.len(),
                                bytes.len()
                            );
                        }
                    }
                });

                // Blocking capture + encode thread.
                tokio::task::spawn_blocking(move || {
                    // Give the data channel a moment to open before streaming.
                    std::thread::sleep(std::time::Duration::from_millis(500));

                    tracing::info!(
                        "Initializing DXGI Desktop Duplication API for live capture..."
                    );

                    #[cfg(target_os = "windows")]
                    {
                        use screen_capture::{PixelFormat, ScreenCapture};

                        match screen_capture::dxgi::WindowsScreenCapture::new(0, 0) {
                            Ok(mut capture) => {
                                let (w, h) = capture.resolution();
                                tracing::info!("DXGI capture active at {}x{}", w, h);

                                // Encoder is (re)built from the viewer-requested
                                // codec. We re-check VIDEO_CODEC each iteration so
                                // a SetCodec arriving at any time switches the
                                // encoder — no reliance on a startup timing window.
                                fn build_encoder(codec: usize) -> Box<dyn video::VideoEncoder + Send> {
                                    if codec == 1 {
                                        tracing::info!("Video encoder: MJPEG (viewer fallback).");
                                        Box::new(video::jpeg::JpegEncoder::new(70))
                                    } else {
                                        match video::h264::H264Encoder::new() {
                                            Ok(e) => { tracing::info!("Video encoder: H.264 (hardware MFT when available, OpenH264 fallback)."); Box::new(e) }
                                            Err(e) => {
                                                tracing::error!("H264 init failed ({}); using MJPEG.", e);
                                                Box::new(video::jpeg::JpegEncoder::new(70))
                                            }
                                        }
                                    }
                                }
                                let mut current_codec = VIDEO_CODEC.load(Ordering::Relaxed);
                                let mut encoder = build_encoder(current_codec);
                                let mut last_codec_label = String::new();
                                sync_codec_label(&*encoder, &mut last_codec_label);
                                let mut last_frame: Option<screen_capture::Frame> = None;
                                let frame_budget = std::time::Duration::from_micros(16_667);
                                loop {
                                    let loop_start = std::time::Instant::now();
                                    // Rebuild the encoder if the viewer changed codec.
                                    let want = VIDEO_CODEC.load(Ordering::Relaxed);
                                    if want != current_codec {
                                        tracing::info!("Codec changed {} -> {}, rebuilding encoder.", current_codec, want);
                                        current_codec = want;
                                        encoder = build_encoder(current_codec);
                                        sync_codec_label(&*encoder, &mut last_codec_label);
                                    }
                                    // Exit if a newer session started (releases DXGI for it).
                                    if CAPTURE_GENERATION.load(Ordering::Relaxed) != my_gen {
                                        tracing::info!("Capture gen {} superseded; stopping capture.", my_gen);
                                        break;
                                    }
                                    // Apply any pending monitor-switch request (take the latest).
                                    let mut target: Option<u32> = None;
                                    while let Ok(idx) = switch_rx.try_recv() {
                                        target = Some(idx);
                                    }
                                    if let Some(idx) = target {
                                        tracing::info!("Switching DXGI capture to monitor {}", idx);
                                        if let Err(e) = capture.switch_monitor(idx) {
                                            tracing::warn!("switch_monitor failed: {}", e);
                                        }
                                    }

                                    let cap_start = std::time::Instant::now();
                                    match capture.capture_frame() {
                                        Ok(frame) => {
                                            CAPTURE_LATENCY_US.store(
                                                cap_start.elapsed().as_micros() as usize,
                                                Ordering::Relaxed,
                                            );
                                            CURRENT_RESOLUTION.store(
                                                ((frame.width as usize) << 16) | (frame.height as usize),
                                                Ordering::Relaxed,
                                            );
                                            last_frame = Some(frame);
                                            let f = last_frame.as_ref().unwrap();
                                            let enc_start = std::time::Instant::now();
                                            let encoded = encoder.encode(f);
                                            sync_codec_label(&*encoder, &mut last_codec_label);
                                            match encoded {
                                                Ok(encoded) if !encoded.data.is_empty() => {
                                                    ENCODE_LATENCY_US.store(
                                                        enc_start.elapsed().as_micros() as usize,
                                                        Ordering::Relaxed,
                                                    );
                                                    let wire = frame_h264(
                                                        &encoded.data,
                                                        encoded.is_keyframe,
                                                    );
                                                    if frame_tx.blocking_send(wire).is_err() {
                                                        break; // receiver gone -> session ended
                                                    }
                                                }
                                                Ok(_) => { /* encoder buffered, no output yet */ }
                                                Err(e) => {
                                                    tracing::error!("H264 encode error: {}", e);
                                                }
                                            }
                                        }
                                        Err(screen_capture::error::CaptureError::Timeout) => {
                                            // Static screen: DXGI returned no new frame. Re-encode
                                            // the last frame so the encoder's periodic keyframe
                                            // timer still fires and mid-stream viewers can sync.
                                            if let Some(f) = last_frame.as_ref() {
                                                let encoded = encoder.encode(f);
                                                sync_codec_label(&*encoder, &mut last_codec_label);
                                                if let Ok(encoded) = encoded {
                                                    if encoded.is_keyframe && !encoded.data.is_empty() {
                                                        let wire = frame_h264(
                                                            &encoded.data,
                                                            encoded.is_keyframe,
                                                        );
                                                        if frame_tx.blocking_send(wire).is_err() {
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        Err(screen_capture::error::CaptureError::DisplayChanged) => {
                                            tracing::warn!(
                                                "Display changed; re-initializing DXGI capture."
                                            );
                                            if let Ok(fresh) =
                                                screen_capture::dxgi::WindowsScreenCapture::new(0, 0)
                                            {
                                                capture = fresh;
                                            }
                                        }
                                        Err(e) => {
                                            tracing::error!("Capture error: {}", e);
                                            std::thread::sleep(std::time::Duration::from_millis(100));
                                        }
                                    }

                                    // H.264 is paced by DXGI frame arrival and the
                                    // hardware encoder's 60 fps target. Only the
                                    // legacy MJPEG fallback uses the RTT-derived
                                    // throttle; sleeping after every hardware
                                    // frame capped 1080p capture far below 60 fps.
                                    if current_codec == 1 {
                                        let rtt = CURRENT_LATENCY.load(Ordering::Relaxed);
                                        let (_q, delay_ms) = adaptive_params(rtt);
                                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                                    } else if let Some(remaining) = frame_budget.checked_sub(loop_start.elapsed()) {
                                        std::thread::sleep(remaining);
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Native DXGI capture failed ({}). Falling back to mock generator.",
                                    e
                                );
                                run_mock_capture(frame_tx, switch_rx);
                            }
                        }

                        // Suppress unused warning when PixelFormat path is compiled.
                        let _ = PixelFormat::Bgra8;
                    }

                    #[cfg(not(target_os = "windows"))]
                    {
                        tracing::warn!(
                            "Non-Windows build: DXGI unavailable, using mock generator."
                        );
                        run_mock_capture(frame_tx, switch_rx);
                    }
                });
            }

            // Host Audio Capture Loop (WASAPI loopback PCM -> audio channel).
            //
            // cpal's Stream is not Send, so capture lives on a dedicated blocking
            // thread that polls the lock-free ring buffer and forwards raw
            // interleaved stereo f32 LE PCM to an async task for the actual send.
            if let Some(channel) = ac {
                let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
                tokio::spawn(async move {
                    use webrtc::data_channel::data_channel_state::RTCDataChannelState;
                    // Wait for the audio channel to open before streaming PCM.
                    loop {
                        match channel.ready_state() {
                            RTCDataChannelState::Open => break,
                            RTCDataChannelState::Closed | RTCDataChannelState::Closing => return,
                            _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                        }
                    }
                    while let Some(bytes) = pcm_rx.recv().await {
                        if channel.ready_state() != RTCDataChannelState::Open {
                            continue;
                        }
                        if channel.send(&bytes.clone().into()).await.is_ok() {
                            BYTES_SENT.fetch_add(bytes.len(), Ordering::Relaxed);
                        }
                    }
                });

                tokio::task::spawn_blocking(move || {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    match remote_core::audio::AudioCapture::new() {
                        Ok(mut capture) => {
                            tracing::info!("WASAPI loopback audio capture active.");

                            // Advertise the normalized stream format: magic
                            // "RCAF" + u32 LE sample_rate + u16 LE channels.
                            // The host resampler converts device loopback audio
                            // (often 192 kHz stereo F32) to 48 kHz stereo so the
                            // data channel carries ~3 Mbps instead of ~12 Mbps.
                            let mut header = Vec::with_capacity(10);
                            header.extend_from_slice(b"RCAF");
                            header.extend_from_slice(&remote_core::audio::STREAM_SAMPLE_RATE.to_le_bytes());
                            header.extend_from_slice(&remote_core::audio::STREAM_CHANNELS.to_le_bytes());
                            let _ = pcm_tx.blocking_send(header);

                            let mut resampler = remote_core::audio::StereoResampler::new(
                                capture.sample_rate,
                                capture.channels,
                            );
                            let mut scratch = vec![0f32; 4096];
                            loop {
                                // Drop audio while muted to honor the viewer toggle
                                // and the permission model.
                                if AUDIO_MUTED.load(Ordering::Relaxed) {
                                    // Keep the ring from overflowing while muted.
                                    while capture.consumer.pop().is_some() {}
                                    resampler = remote_core::audio::StereoResampler::new(
                                        capture.sample_rate,
                                        capture.channels,
                                    );
                                    std::thread::sleep(std::time::Duration::from_millis(20));
                                    continue;
                                }

                                let n = capture.consumer.pop_slice(&mut scratch);
                                if n == 0 {
                                    std::thread::sleep(std::time::Duration::from_millis(5));
                                    continue;
                                }

                                let pcm = resampler.process(&scratch[..n]);
                                if pcm.is_empty() {
                                    continue;
                                }
                                // Serialize f32 samples as little-endian bytes.
                                let mut bytes = Vec::with_capacity(pcm.len() * 4);
                                for &s in &pcm {
                                    bytes.extend_from_slice(&s.to_le_bytes());
                                }
                                if pcm_tx.blocking_send(bytes).is_err() {
                                    break; // viewer gone -> session ended
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!("Audio capture unavailable: {}", e);
                        }
                    }
                });
            }

            let offer = match webrtc::peer_connection::sdp::session_description::RTCSessionDescription::offer(sdp) {
                Ok(o) => o,
                Err(e) => {
                    error!("Invalid remote SDP offer: {}", e);
                    *session.active_client.write().await = None;
                    *session.active_session_id.write().await = None;
                    *session.active_since.write().await = None;
                    return Err("Invalid remote SDP offer".into());
                }
            };
            if let Err(e) = transport.peer_connection.set_remote_description(offer).await {
                error!("set_remote_description failed: {}", e);
                *session.active_client.write().await = None;
                *session.active_session_id.write().await = None;
                *session.active_since.write().await = None;
                return Err("Failed to apply remote SDP offer".into());
            }
            let answer = match transport.peer_connection.create_answer(None).await {
                Ok(a) => a,
                Err(e) => {
                    error!("create_answer failed: {}", e);
                    return Err("Failed to create SDP answer".into());
                }
            };
            if let Err(e) = transport.peer_connection.set_local_description(answer.clone()).await {
                error!("set_local_description failed: {}", e);
                return Err("Failed to apply local SDP answer".into());
            }

            // Sign the host identity into the answer so the viewer can verify
            // it is talking to the host whose public key it discovered.
            let host_proof = {
                let identity = app_handle.state::<remote_core::security::Identity>();
                make_auth_proof(
                    identity.inner(),
                    "answer",
                    &session_id,
                    &local_device_name(),
                    &local_platform(),
                )
            };
            c.send_sdp_answer(&session_id, &answer.sdp, Some(&host_proof)).await;
            // The viewer must receive the answer before adding ICE candidates.
            tokio::spawn(async move {
                while let Some(candidate) = ice_rx.recv().await {
                    c_clone.send_ice_candidate(&sid, &candidate.candidate, candidate.sdp_mid, candidate.sdp_mline_index).await;
                }
            });

            let transport = std::sync::Arc::new(transport);
            *session.webrtc.write().await = Some(transport.clone());

            let pending: Vec<_> = session.pending_ice.write().await.drain(..).collect();
            for ice in pending {
                let _ = transport.peer_connection.add_ice_candidate(ice).await;
            }
            return Ok(());
        }

    // Transport initialization failed: release any session state we set.
    *session.active_client.write().await = None;
    *session.active_session_id.write().await = None;
    *session.active_since.write().await = None;
    Err("Failed to initialize WebRTC transport".into())
}

#[tauri::command]
async fn send_input_event(event: input::InputEvent, session: tauri::State<'_, AppSession>) -> Result<(), String> {
    let packet = DataPacket::Input(event);
    let bytes = bincode::serialize(&packet).map_err(|e| e.to_string())?;
    
    if let Some(transport) = session.webrtc.read().await.as_ref() {
        if let Some(dc) = &transport.data_channel {
            let _ = dc.send(&bytes.into()).await;
        }
    }
    Ok(())
}

/// Viewer-side: finish the current session and cancel its background state
/// watcher and data loop. Only the data loop belonging to the current session
/// generation may end the session, so a stale loop from a replaced connection
/// can never clobber a newer session.
async fn end_viewer_session(app: &tauri::AppHandle, session_gen: usize, reason: &str) {
    if session_gen != VIEWER_SESSION_GEN.load(Ordering::Relaxed) {
        return;
    }
    // Invalidate the state watcher before closing so a late WebRTC
    // "disconnected"/"failed" event cannot start an ICE-restart offer for a
    // session that has already ended.
    VIEWER_SESSION_GEN.fetch_add(1, Ordering::Relaxed);
    clear_remote_stats();
    let st = app.state::<AppSession>();
    st.file_acks.lock().await.clear();
    let previous_state = st.connection_state.read().await.clone();
    let old_transport = st.webrtc.write().await.take();
    *st.active_session_id.write().await = None;
    if let Some(transport) = old_transport {
        let _ = transport.peer_connection.close().await;
    }
    if previous_state != "idle" && previous_state != "ended" {
        *st.connection_state.write().await = "ended".to_string();
        let _ = app.emit_all(
            "connection_state_changed",
            serde_json::json!({ "state": "ended" }),
        );
    }
    info!("Viewer session ended ({}).", reason);
}

#[tauri::command]
async fn terminate_host_session(session: tauri::State<'_, AppSession>) -> Result<(), String> {
    info!("Terminating active session");
    // Cancel any viewer-side reconnect/state watcher for this session.
    VIEWER_SESSION_GEN.fetch_add(1, Ordering::Relaxed);
    session.file_acks.lock().await.clear();
    // Stop the capture thread (releases DXGI) by advancing the generation.
    CAPTURE_GENERATION.fetch_add(1, Ordering::Relaxed);
    if let Some(transport) = session.webrtc.write().await.take() {
        if let Some(dc) = &transport.data_channel {
            let packet = DataPacket::Disconnect;
            if let Ok(bytes) = bincode::serialize(&packet) {
                let _ = dc.send(&bytes.into()).await;
            }
        }
        let _ = transport.peer_connection.close().await;
    }
    *session.pending_offer.write().await = None;
    *session.active_client.write().await = None;
    *session.active_session_id.write().await = None;
    *session.active_since.write().await = None;
    *session.disconnected_since.write().await = None;
    *session.connection_state.write().await = "idle".to_string();
    *session.expected_host_key.write().await = None;
    AUDIO_MUTED.store(false, Ordering::Relaxed);
    clear_remote_stats();
    session.pending_ice.write().await.clear();
    Ok(())
}

async fn cleanup_host_session(session: &AppSession) {
    CAPTURE_GENERATION.fetch_add(1, Ordering::Relaxed);
    AUDIO_MUTED.store(false, Ordering::Relaxed);
    clear_remote_stats();
    let transport = session.webrtc.write().await.take();
    if let Some(transport) = transport {
        let _ = transport.peer_connection.close().await;
    }
    *session.active_client.write().await = None;
    *session.active_session_id.write().await = None;
    *session.active_since.write().await = None;
    *session.disconnected_since.write().await = None;
    *session.connection_state.write().await = "idle".to_string();
    session.pending_ice.write().await.clear();
}

async fn renegotiate_host_offer(
    state: &AppSession,
    client: &SignalingClient,
    app_handle: &tauri::AppHandle,
    session_id: &str,
    sdp: String,
) {
    let transport = match state.webrtc.read().await.clone() {
        Some(t) => t,
        None => return,
    };
    let offer = match webrtc::peer_connection::sdp::session_description::RTCSessionDescription::offer(sdp) {
        Ok(o) => o,
        Err(e) => {
            error!("Invalid renegotiation offer for {}: {}", session_id, e);
            return;
        }
    };
    if let Err(e) = transport.peer_connection.set_remote_description(offer).await {
        error!("Renegotiation set_remote_description failed: {}", e);
        return;
    }
    let answer = match transport.peer_connection.create_answer(None).await {
        Ok(a) => a,
        Err(e) => {
            error!("Renegotiation create_answer failed: {}", e);
            return;
        }
    };
    if let Err(e) = transport.peer_connection.set_local_description(answer.clone()).await {
        error!("Renegotiation set_local_description failed: {}", e);
        return;
    }
    let host_proof = {
        let identity = app_handle.state::<remote_core::security::Identity>();
        make_auth_proof(
            identity.inner(),
            "answer",
            session_id,
            &local_device_name(),
            &local_platform(),
        )
    };
    client
        .send_sdp_answer(session_id, &answer.sdp, Some(&host_proof))
        .await;
    info!("Host answered ICE restart/renegotiation for session {}", session_id);
}

async fn handle_signaling_event(
    event: SignalingEvent,
    app_handle: &tauri::AppHandle,
    client: &SignalingClient,
) {
    match event {
        SignalingEvent::SdpOffer {
            session_id,
            sdp,
            viewer_address,
            viewer_auth,
            ..
        } => {
            let state_handle = app_handle.state::<AppSession>();
            let state = state_handle.inner();

            let Some(proof) = viewer_auth else {
                warn!("Rejected SDP offer for {} without an authentication proof", session_id);
                client
                    .send_session_rejected(&session_id, Some("Missing authentication proof"))
                    .await;
                return;
            };

            let client_identity = match verify_and_track_offer(state, &session_id, &proof, viewer_address).await {
                Ok(identity) => identity,
                Err(reason) => {
                    warn!("Rejected unauthenticated offer for {}: {}", session_id, reason);
                    client
                        .send_session_rejected(&session_id, Some("Authentication failed"))
                        .await;
                    return;
                }
            };

            let active_sid = state.active_session_id.read().await.clone();
            let has_transport = state.webrtc.read().await.is_some();

            if has_transport {
                if active_sid.as_deref() == Some(session_id.as_str()) {
                    let same_peer = state
                        .active_client
                        .read()
                        .await
                        .as_ref()
                        .map(|c| c.public_key.eq_ignore_ascii_case(&client_identity.public_key))
                        .unwrap_or(false);
                    if same_peer {
                        renegotiate_host_offer(state, client, app_handle, &session_id, sdp).await;
                        return;
                    }
                }
                warn!("Rejecting offer for {}: host already has an active session", session_id);
                client
                    .send_session_rejected(&session_id, Some("Host is busy with another session"))
                    .await;
                return;
            }

            let is_auto = *state.auto_accept.read().await;
            let is_trusted = state
                .trusted_devices
                .read()
                .await
                .contains_key(&client_identity.public_key.to_uppercase());

            if is_auto && is_trusted {
                info!(
                    "Auto-accepting trusted device {} ({}) for session {}",
                    client_identity.name, client_identity.device_id, session_id
                );
                let permissions = default_session_permissions();
                if let Err(e) = process_offer_internal(
                    state,
                    client.clone(),
                    session_id,
                    sdp,
                    Some(client_identity),
                    permissions,
                    app_handle.clone(),
                )
                .await
                {
                    error!("Auto-accept failed: {}", e);
                }
            } else {
                if is_auto && !is_trusted {
                    info!(
                        "Auto-accept is enabled, but {} is not a trusted device; prompting host.",
                        client_identity.name
                    );
                }
                state.pending_ice.write().await.clear();
                let old_session = {
                    let mut pending = state.pending_offer.write().await;
                    let old = pending
                        .as_ref()
                        .filter(|p| p.session_id != session_id)
                        .map(|p| p.session_id.clone());
                    *pending = Some(PendingOffer {
                        session_id: session_id.clone(),
                        sdp,
                        client: client_identity,
                    });
                    old
                };
                if let Some(old_sid) = old_session {
                    client
                        .send_session_rejected(&old_sid, Some("Superseded by another connection request"))
                        .await;
                }
                info!("Host awaiting approval for session {}", session_id);
            }
        }

        SignalingEvent::SdpAnswer {
            session_id,
            sdp,
            host_auth,
        } => {
            info!("Client received SDP Answer for session: {}", session_id);
            let state_handle = app_handle.state::<AppSession>();
            let state = state_handle.inner();

            // Ignore stale answers for a previous/other session.
            if state.active_session_id.read().await.as_deref() != Some(session_id.as_str()) {
                return;
            }

            let expected_host = state.expected_host_key.read().await.clone();
            if let Some(expected_key) = expected_host.filter(|k| !k.trim().is_empty()) {
                let Some(proof) = host_auth else {
                    warn!("Rejected SDP answer for {}: missing host authentication proof", session_id);
                    *state.connection_state.write().await = "failed".to_string();
                    let _ = app_handle.emit_all(
                        "connection_state_changed",
                        serde_json::json!({
                            "state": "failed",
                            "reason": "Host identity could not be verified"
                        }),
                    );
                    return;
                };
                if let Err(reason) =
                    validate_auth_proof(&proof, "answer", &session_id, Some(&expected_key))
                {
                    error!("Rejected SDP answer for {}: {}", session_id, reason);
                    *state.connection_state.write().await = "failed".to_string();
                    let _ = app_handle.emit_all(
                        "connection_state_changed",
                        serde_json::json!({
                            "state": "failed",
                            "reason": format!("Host authentication failed: {}", reason)
                        }),
                    );
                    return;
                }
            }

            let transport_opt = state.webrtc.read().await.clone();
            if let Some(transport) = transport_opt {
                let answer = match webrtc::peer_connection::sdp::session_description::RTCSessionDescription::answer(sdp) {
                    Ok(a) => a,
                    Err(e) => {
                        error!("Invalid SDP answer for {}: {}", session_id, e);
                        return;
                    }
                };
                {
                    let mut phase = state.connection_state.write().await;
                    if phase.as_str() == "awaiting_answer" {
                        *phase = "connecting".to_string();
                        let _ = app_handle.emit_all("connection_state_changed", serde_json::json!({"state":"connecting"}));
                    }
                }
                if let Err(e) = transport.peer_connection.set_remote_description(answer).await {
                    error!("Failed to apply SDP answer: {}", e);
                    *state.connection_state.write().await = "failed".to_string();
                    let _ = app_handle.emit_all("connection_state_changed", serde_json::json!({
                        "state":"failed", "reason":"Could not establish a session with the host."
                    }));
                    return;
                }
                // Older hosts may have sent candidates ahead of the answer.
                let pending: Vec<_> = state.pending_ice.write().await.drain(..).collect();
                for ice in pending {
                    if let Err(e) = transport.peer_connection.add_ice_candidate(ice).await {
                        warn!("Failed to apply queued ICE candidate: {}", e);
                    }
                }
            }
        }

        SignalingEvent::IceCandidate {
            session_id,
            candidate,
            sdp_mid,
            sdp_m_line_index,
        } => {
            info!("Received remote ICE candidate");
            let state_handle = app_handle.state::<AppSession>();
            let state = state_handle.inner();
            if let Some(active) = state.active_session_id.read().await.clone() {
                if active != session_id {
                    return;
                }
            }
            let init = webrtc::ice_transport::ice_candidate::RTCIceCandidateInit {
                candidate,
                sdp_mid,
                sdp_mline_index: sdp_m_line_index,
                username_fragment: None,
            };
            let transport_opt = state.webrtc.read().await.clone();
            if let Some(transport) = transport_opt {
                if transport.peer_connection.remote_description().await.is_none() {
                    state.pending_ice.write().await.push(init);
                } else if let Err(e) = transport.peer_connection.add_ice_candidate(init).await {
                    warn!("Failed to apply ICE candidate: {}", e);
                }
            } else {
                state.pending_ice.write().await.push(init);
            }
        }

        SignalingEvent::SessionRejected { session_id, reason } => {
            let state_handle = app_handle.state::<AppSession>();
            let state = state_handle.inner();
            if state.active_session_id.read().await.as_deref() == Some(session_id.as_str()) {
                let message = reason
                    .filter(|r| !r.trim().is_empty())
                    .unwrap_or_else(|| "Connection request was rejected by the host".to_string());
                info!("Viewer session {} rejected: {}", session_id, message);
                // Invalidate this session's watcher/data loop before closing so
                // the peer-connection "closed" event cannot overwrite the
                // rejection with an "ended" state (which would hide the reason).
                VIEWER_SESSION_GEN.fetch_add(1, Ordering::Relaxed);
                state.file_acks.lock().await.clear();
                *state.active_session_id.write().await = None;
                let rejected_transport = state.webrtc.write().await.take();
                if let Some(transport) = rejected_transport {
                    let _ = transport.peer_connection.close().await;
                }
                *state.connection_state.write().await = "failed".to_string();
                let _ = app_handle.emit_all(
                    "connection_state_changed",
                    serde_json::json!({ "state": "failed", "reason": message }),
                );
            }
        }

        SignalingEvent::PeerDisconnected { session_id, reason } => {
            info!(
                "Signaling peer disconnected for session {}: {}",
                session_id,
                reason.unwrap_or_else(|| "unknown".to_string())
            );
            // An active P2P media path can survive a signaling reconnect, so
            // let real WebRTC state events drive the UI once connected.
        }

        SignalingEvent::ViewerLeft { session_id } => {
            let state_handle = app_handle.state::<AppSession>();
            let state = state_handle.inner();
            let pending_matches = state
                .pending_offer
                .read()
                .await
                .as_ref()
                .map(|p| p.session_id == session_id)
                .unwrap_or(false);
            if pending_matches {
                info!("Pending viewer left session {}", session_id);
                *state.pending_offer.write().await = None;
                state.pending_ice.write().await.clear();
            }
            if state.active_session_id.read().await.as_deref() == Some(session_id.as_str()) {
                // Keep an already-established P2P media path alive across a
                // transient viewer signaling reconnect; real WebRTC state
                // events (and the Disconnect packet) handle true teardown.
                info!(
                    "Active viewer disconnected from signaling for session {}; keeping P2P session until WebRTC fails",
                    session_id
                );
            }
        }

        _ => {}
    }
}

fn main() {
    // Logging: write to BOTH stdout (visible when launched from a console in
    // debug builds) and a log file. The release build uses the Windows GUI
    // subsystem (no console), so the file is the reliable way to read logs.
    //
    // Log location: <REMOTE_CONTROL_DATA_DIR or %TEMP%>/remote-control.log
    let log_dir = std::env::var("REMOTE_CONTROL_DATA_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("remote-control.log");

    match std::fs::File::create(&log_path) {
        Ok(file) => {
            // File layer (no ANSI). We log the path to stdout too, in case a
            // console is attached.
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .init();
            tracing::info!("Logging to {}", log_path.display());
        }
        Err(_) => {
            // Fall back to stdout-only if the file can't be created.
            tracing_subscriber::fmt::init();
        }
    }

    tauri::Builder::default()
        .setup(|app| {
            // Data directory holds the persistent device identity (identity.key)
            // and other per-install state. It can be overridden with
            // REMOTE_CONTROL_DATA_DIR so a SECOND instance on the same machine
            // gets its own Device ID — required for the single-PC loopback
            // self-test (one instance as host, one as viewer).
            let app_data_dir = match std::env::var("REMOTE_CONTROL_DATA_DIR") {
                Ok(dir) if !dir.is_empty() => std::path::PathBuf::from(dir),
                _ => app
                    .path_resolver()
                    .app_data_dir()
                    .unwrap_or_else(|| std::path::PathBuf::from(".")),
            };
            if !app_data_dir.exists() {
                std::fs::create_dir_all(&app_data_dir).expect("Failed to create app data directory");
            }
            
            let identity = remote_core::security::Identity::load_or_generate(app_data_dir.clone());
            let public_key_hex = identity.public_key_hex();
            let device_id_short = identity.short_device_id();
            let device_name = local_device_name();
            let platform = local_platform();
            let trusted_devices = load_trusted_devices(&app_data_dir);
            app.manage(identity);
            app.manage(AppSession { 
                webrtc: tokio::sync::RwLock::new(None),
                pending_offer: tokio::sync::RwLock::new(None),
                pending_ice: tokio::sync::RwLock::new(Vec::new()),
                active_client: tokio::sync::RwLock::new(None),
                auto_accept: tokio::sync::RwLock::new(false),
                permissions: tokio::sync::RwLock::new(default_session_permissions()),
                active_session_id: tokio::sync::RwLock::new(None),
                active_since: tokio::sync::RwLock::new(None),
                disconnected_since: tokio::sync::RwLock::new(None),
                connection_state: tokio::sync::RwLock::new("idle".to_string()),
                expected_host_key: tokio::sync::RwLock::new(None),
                seen_nonces: tokio::sync::Mutex::new(HashMap::new()),
                file_acks: tokio::sync::Mutex::new(HashMap::new()),
                trusted_devices: tokio::sync::RwLock::new(trusted_devices),
                data_dir: app_data_dir,
            });
            // Manage the signaling state up front (as None) so commands never
            // panic on unmanaged state before the connect task completes.
            let signaling_state: SignalingState = std::sync::Arc::new(tokio::sync::RwLock::new(None));
            app.manage(signaling_state.clone());
            
            // Start Telemetry Loop
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                    let sent = BYTES_SENT.swap(0, Ordering::Relaxed);
                    let recv = BYTES_RECEIVED.swap(0, Ordering::Relaxed);
                    let total_bits = (sent + recv) * 8;
                    let kbps = total_bits / 1000;
                    CURRENT_BITRATE.store(kbps, Ordering::Relaxed);
                    let frames = FRAMES_SENT.swap(0, Ordering::Relaxed);
                    CURRENT_FPS.store(frames, Ordering::Relaxed);

                    // CURRENT_LATENCY is now populated by the real ping/pong RTT
                    // probe in the host data loop (DataPacket::Ping/Pong), not a
                    // synthetic value.
                }
            });
            
            // Start Signaling Client in background with automatic reconnect.
            //
            // The signaling endpoint can be overridden at runtime via the
            // REMOTE_CONTROL_SIGNALING_URL environment variable. This keeps the
            // deployed Render.com instance as the zero-config default while
            // allowing self-hosted / LAN signaling servers for private testing.
            let signaling_url = std::env::var("REMOTE_CONTROL_SIGNALING_URL")
                .unwrap_or_else(|_| "wss://remote-control-y1jb.onrender.com".to_string());
            let app_handle: tauri::AppHandle = app.handle().clone();
            let signaling_state_bg = signaling_state.clone();
            tauri::async_runtime::spawn(async move {
                let mut backoff_secs: u64 = 2;
                let mut resume_session_id: Option<String> = None;
                loop {
                    match networking::signaling::SignalingClient::connect(
                        &signaling_url,
                        &device_id_short,
                        &device_name,
                        &platform,
                        &public_key_hex,
                        resume_session_id.as_deref(),
                    )
                    .await
                    {
                        Ok(client) => {
                            info!("Connected to signaling server as {} ({})", device_id_short, device_name);
                            backoff_secs = 2;
                            *signaling_state_bg.write().await = Some(client.clone());

                            let mut events_rx = client.subscribe_events();
                            loop {
                                match events_rx.recv().await {
                                    Ok(SignalingEvent::Disconnected) => {
                                        info!("Signaling connection closed.");
                                        break;
                                    }
                                    Ok(SignalingEvent::HostRegistered { session_id }) => {
                                        info!("Registered host signaling session {}", session_id);
                                        resume_session_id = Some(session_id);
                                    }
                                    Ok(event) => {
                                        handle_signaling_event(event, &app_handle, &client).await;
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                        warn!("Signaling event receiver lagged; skipped {} events", skipped);
                                        continue;
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                }
                            }
                            *signaling_state_bg.write().await = None;
                            info!("Signaling disconnected; reconnecting in {}s...", backoff_secs);
                        }
                        Err(e) => {
                            error!(
                                "Failed to connect to signaling server: {} (retrying in {}s)",
                                e, backoff_secs
                            );
                            *signaling_state_bg.write().await = None;
                        }
                    }
                    tokio::time::sleep(tokio::time::Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(30);
                }
            });
            
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_devices,
            get_diagnostics,
            report_decode_latency,
            connect_to_device,
            request_monitors,
            sync_clipboard,
            read_local_clipboard,
            get_connection_state,
            get_trusted_devices,
            remove_trusted_device,
            switch_monitor,
            send_input_event,
            toggle_audio,
            set_codec,
            send_file,
            get_local_device_id,
            get_host_session_status,
            approve_connection,
            terminate_host_session,
            toggle_auto_accept,
            get_auto_accept
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
