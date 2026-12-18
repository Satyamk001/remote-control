use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::{mpsc, broadcast, RwLock};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message};
use url::Url;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HostInfo {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "deviceId")]
    pub device_id: String,
    /// Human-readable machine name advertised by the host.
    #[serde(default)]
    pub name: Option<String>,
    /// Operating system advertised by the host (e.g. "Windows").
    #[serde(default)]
    pub platform: Option<String>,
    /// Full Ed25519 public key of the host, used by viewers to verify the
    /// signed SDP answer.
    #[serde(rename = "publicKey", default)]
    pub public_key: Option<String>,
}

/// Identity of the viewer, carried on join/sdp_offer so the host can show
/// exactly who is asking for access before approving.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ViewerInfo {
    pub name: Option<String>,
    #[serde(rename = "deviceId")]
    pub device_id: Option<String>,
    pub platform: Option<String>,
    pub address: Option<String>,
    #[serde(rename = "publicKey", default)]
    pub public_key: Option<String>,
}

/// Signed identity proof exchanged during the SDP handshake. The signature
/// binds the session ID, device ID, full public key, display metadata, a
/// timestamp and a one-time nonce so offers/answers cannot be replayed or
/// tampered with by the signaling server or a network attacker.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AuthProof {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "deviceId")]
    pub device_id: String,
    #[serde(rename = "publicKey")]
    pub public_key: String,
    pub name: String,
    pub platform: String,
    pub timestamp: i64,
    pub nonce: String,
    pub signature: String,
}

impl AuthProof {
    /// Deterministic canonical byte string that both sides sign/verify.
    /// `kind` is "offer" for a viewer proof or "answer" for a host proof.
    pub fn canonical_message(&self, kind: &str) -> String {
        serde_json::to_string(&(
            kind,
            &self.session_id,
            &self.device_id,
            &self.public_key,
            &self.name,
            &self.platform,
            self.timestamp,
            &self.nonce,
        ))
        .unwrap_or_default()
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
pub enum SignalingEvent {
    #[serde(rename = "hosts_list")]
    HostsList { hosts: Vec<HostInfo> },
    #[serde(rename = "host_registered")]
    HostRegistered {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    #[serde(rename = "sdp_offer")]
    SdpOffer {
        #[serde(rename = "sessionId")]
        session_id: String,
        sdp: String,
        #[serde(rename = "viewerName", default)]
        viewer_name: Option<String>,
        #[serde(rename = "viewerDeviceId", default)]
        viewer_device_id: Option<String>,
        #[serde(rename = "viewerPlatform", default)]
        viewer_platform: Option<String>,
        #[serde(rename = "viewerAddress", default)]
        viewer_address: Option<String>,
        #[serde(rename = "viewerAuth", default)]
        viewer_auth: Option<AuthProof>,
    },
    #[serde(rename = "sdp_answer")]
    SdpAnswer {
        #[serde(rename = "sessionId")]
        session_id: String,
        sdp: String,
        #[serde(rename = "hostAuth", default)]
        host_auth: Option<AuthProof>,
    },
    #[serde(rename = "ice_candidate")]
    IceCandidate {
        #[serde(rename = "sessionId")]
        session_id: String,
        candidate: String,
        #[serde(rename = "sdpMid")]
        sdp_mid: Option<String>,
        #[serde(rename = "sdpMLineIndex")]
        sdp_m_line_index: Option<u16>,
    },
    #[serde(rename = "viewer_joined")]
    ViewerJoined {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    #[serde(rename = "session_rejected")]
    SessionRejected {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Sent to a viewer when the host's signaling connection drops or the
    /// host session is removed.
    #[serde(rename = "peer_disconnected")]
    PeerDisconnected {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Sent to a host when a pending viewer disconnects from signaling.
    #[serde(rename = "viewer_left")]
    ViewerLeft {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    /// Local-only event emitted when the signaling WebSocket closes so the
    /// background loop can reconnect.
    #[serde(rename = "disconnected")]
    Disconnected,
    #[serde(other)]
    Unknown,
}

#[derive(Clone)]
pub struct SignalingClient {
    tx: mpsc::Sender<Message>,
    pub hosts: Arc<RwLock<Vec<HostInfo>>>,
    pub events_tx: broadcast::Sender<SignalingEvent>,
}

impl SignalingClient {
    pub fn subscribe_events(&self) -> broadcast::Receiver<SignalingEvent> {
        self.events_tx.subscribe()
    }

    pub async fn connect(
        url: &str,
        device_id: &str,
        device_name: &str,
        platform: &str,
        public_key: &str,
        resume_session_id: Option<&str>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = Url::parse(url)?.into_client_request()?;
        request.headers_mut().insert("ngrok-skip-browser-warning", "1".parse().unwrap());
        
        let (ws_stream, _) = connect_async(request).await?;
        let (mut write, mut read) = ws_stream.split();

        let (tx, mut rx) = mpsc::channel::<Message>(32);
        let hosts = Arc::new(RwLock::new(Vec::new()));
        let hosts_clone = hosts.clone();

        let (events_tx, _events_rx) = broadcast::channel(128);
        let events_tx_read = events_tx.clone();
        let events_tx_write = events_tx.clone();

        let tx_clone = tx.clone();
        
        // Read loop
        tokio::spawn(async move {
            while let Some(msg) = read.next().await {
                if let Ok(Message::Text(text)) = msg {
                    if let Ok(event) = serde_json::from_str::<SignalingEvent>(&text) {
                        if let SignalingEvent::HostsList { ref hosts } = event {
                            *hosts_clone.write().await = hosts.clone();
                        }
                        let _ = events_tx_read.send(event);
                    }
                }
            }
            let _ = events_tx_read.send(SignalingEvent::Disconnected);
        });

        // Write loop
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if write.send(msg).await.is_err() {
                    let _ = events_tx_write.send(SignalingEvent::Disconnected);
                    break;
                }
            }
        });

        let client = Self { tx: tx_clone, hosts, events_tx };

        // Register host, advertising the machine name + OS so viewers can
        // recognize this PC in the device list, plus the full public key so
        // viewers can authenticate the host's signed SDP answer.
        let mut reg_msg = serde_json::json!({
            "type": "register_host",
            "deviceId": device_id,
            "name": device_name,
            "platform": platform,
            "publicKey": public_key
        });
        if let Some(resume) = resume_session_id.filter(|s| !s.trim().is_empty()) {
            reg_msg["sessionId"] = serde_json::Value::String(resume.to_string());
        }
        client.tx.send(Message::Text(reg_msg.to_string())).await?;

        Ok(client)
    }

    pub async fn request_hosts_update(&self) {
        let msg = serde_json::json!({ "type": "get_hosts" });
        let _ = self.tx.send(Message::Text(msg.to_string())).await;
    }

    pub async fn send_join_session(&self, session_id: &str, viewer: &ViewerInfo) {
        let msg = serde_json::json!({
            "type": "join_session",
            "sessionId": session_id,
            "deviceId": viewer.device_id,
            "name": viewer.name,
            "platform": viewer.platform,
            "publicKey": viewer.public_key
        });
        let _ = self.tx.send(Message::Text(msg.to_string())).await;
    }

    pub async fn send_sdp_offer(
        &self,
        session_id: &str,
        sdp: &str,
        viewer: &ViewerInfo,
        auth: Option<&AuthProof>,
    ) {
        let msg = SignalingEvent::SdpOffer {
            session_id: session_id.to_string(),
            sdp: sdp.to_string(),
            viewer_name: viewer.name.clone(),
            viewer_device_id: viewer.device_id.clone(),
            viewer_platform: viewer.platform.clone(),
            viewer_address: viewer.address.clone(),
            viewer_auth: auth.cloned(),
        };
        let _ = self.tx.send(Message::Text(serde_json::to_string(&msg).unwrap())).await;
    }

    pub async fn send_sdp_answer(
        &self,
        session_id: &str,
        sdp: &str,
        host_auth: Option<&AuthProof>,
    ) {
        let msg = SignalingEvent::SdpAnswer {
            session_id: session_id.to_string(),
            sdp: sdp.to_string(),
            host_auth: host_auth.cloned(),
        };
        let _ = self.tx.send(Message::Text(serde_json::to_string(&msg).unwrap())).await;
    }

    pub async fn send_session_rejected(&self, session_id: &str, reason: Option<&str>) {
        let msg = SignalingEvent::SessionRejected {
            session_id: session_id.to_string(),
            reason: reason.map(|r| r.to_string()),
        };
        let _ = self.tx.send(Message::Text(serde_json::to_string(&msg).unwrap())).await;
    }

    pub async fn send_ice_candidate(&self, session_id: &str, candidate: &str, sdp_mid: Option<String>, sdp_m_line_index: Option<u16>) {
        let msg = SignalingEvent::IceCandidate {
            session_id: session_id.to_string(),
            candidate: candidate.to_string(),
            sdp_mid,
            sdp_m_line_index,
        };
        let _ = self.tx.send(Message::Text(serde_json::to_string(&msg).unwrap())).await;
    }
}
