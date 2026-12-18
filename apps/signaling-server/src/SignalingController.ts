import { SessionManager } from './SessionManager';
import { ConnectionManager } from './ConnectionManager';
import { SignalingMessage } from './types';

export class SignalingController {
    constructor(
        private sessionManager: SessionManager,
        private connectionManager: ConnectionManager
    ) {}

    public handleMessage(connectionId: string, message: SignalingMessage, remoteAddress?: string): void {
        if (!message || typeof message.type !== 'string') {
            console.warn('[AUDIT] Invalid message format received');
            return;
        }

        console.log(`[AUDIT] Processing signaling message: ${message.type}`);
        switch (message.type) {
            case 'register_host': {
                let session = undefined as ReturnType<SessionManager['createSession']> | undefined;
                if (message.sessionId) {
                    const existing = this.sessionManager.getSession(message.sessionId);
                    if (existing && existing.deviceId === message.deviceId) {
                        const liveHost = this.connectionManager.getConnection(existing.hostId);
                        if (!liveHost) {
                            session = this.sessionManager.resumeSession(
                                existing.id,
                                connectionId,
                                message.name,
                                message.platform,
                                message.publicKey
                            ) ?? undefined;
                        }
                    }
                }
                if (!session) {
                    session = this.sessionManager.createSession(
                        connectionId,
                        message.deviceId,
                        message.name,
                        message.platform,
                        message.publicKey,
                        message.sessionId
                    );
                }
                this.connectionManager.sendMessage(connectionId, {
                    type: 'host_registered',
                    sessionId: session.id
                });
                break;
            }
                
            case 'get_hosts':
                // Only advertise sessions with a live host signaling connection;
                // detached sessions are kept briefly for resume but hidden.
                const sessions = Array.from(this.sessionManager.getAllSessions().values())
                    .filter(s => s.detachedAt === undefined);
                const hosts = sessions.map(s => ({
                    sessionId: s.id,
                    deviceId: s.deviceId,
                    name: s.hostName,
                    platform: s.hostPlatform,
                    publicKey: s.hostPublicKey
                }));
                this.connectionManager.sendMessage(connectionId, {
                    type: 'hosts_list',
                    hosts: hosts
                });
                break;
                
            case 'join_session': {
                const success = this.sessionManager.joinSession(message.sessionId, connectionId, {
                    name: message.name,
                    deviceId: message.deviceId,
                    platform: message.platform,
                    address: remoteAddress,
                });
                if (!success) {
                    this.connectionManager.sendMessage(connectionId, {
                        type: 'error',
                        message: 'Session not found or already full'
                    });
                } else {
                    const s = this.sessionManager.getSession(message.sessionId);
                    if (s) {
                        this.connectionManager.sendMessage(s.hostId, {
                            type: 'viewer_joined',
                            sessionId: s.id,
                            viewerName: s.viewerName,
                            viewerDeviceId: s.viewerDeviceId,
                            viewerPlatform: s.viewerPlatform,
                            viewerAddress: s.viewerAddress
                        });
                    }
                }
                break;
            }

            case 'session_rejected': {
                const s = this.sessionManager.getSession(message.sessionId);
                if (!s || connectionId !== s.hostId) {
                    break;
                }
                const viewerId = s.viewerId;
                if (viewerId) {
                    this.connectionManager.sendMessage(viewerId, {
                        type: 'session_rejected',
                        sessionId: s.id,
                        reason: message.reason || 'Connection request was rejected by the host'
                    });
                }
                this.sessionManager.clearViewer(s.id, viewerId || '');
                break;
            }
                
            case 'sdp_offer':
            case 'sdp_answer':
            case 'ice_candidate': {
                const s = this.sessionManager.getSession(message.sessionId);
                if (s) {
                    // Route to the *other* party
                    const targetId = connectionId === s.hostId ? s.viewerId : s.hostId;
                    if (targetId) {
                        // Attach viewer metadata to offers relayed to the host so
                        // it can display who is requesting access before approval.
                        // The signed `viewerAuth` proof and host `hostAuth` proof are
                        // end-to-end fields and are preserved untouched.
                        const outbound = message.type === 'sdp_offer' && connectionId !== s.hostId
                            ? {
                                ...message,
                                viewerName: message.viewerName ?? s.viewerName,
                                viewerDeviceId: message.viewerDeviceId ?? s.viewerDeviceId,
                                viewerPlatform: message.viewerPlatform ?? s.viewerPlatform,
                                viewerAddress: message.viewerAddress ?? s.viewerAddress ?? remoteAddress,
                            }
                            : message;
                        this.connectionManager.sendMessage(targetId, outbound);
                    }
                }
                break;
            }
        }
    }

    public handleDisconnect(connectionId: string): void {
        const events = this.sessionManager.handleDisconnect(connectionId);

        for (const { sessionId, viewerId } of events.hostLeft) {
            if (viewerId) {
                this.connectionManager.sendMessage(viewerId, {
                    type: 'peer_disconnected',
                    sessionId,
                    reason: 'Host disconnected from signaling'
                });
            }
        }

        for (const { sessionId, hostId } of events.viewerLeft) {
            this.connectionManager.sendMessage(hostId, {
                type: 'viewer_left',
                sessionId
            });
        }

        this.connectionManager.removeConnection(connectionId);
    }
}
