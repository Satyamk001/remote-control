import * as crypto from 'crypto';

export interface Session {
    id: string;
    hostId: string;
    deviceId: string;
    hostName?: string | undefined;
    hostPlatform?: string | undefined;
    hostPublicKey?: string | undefined;
    viewerId: string | null;
    viewerName?: string | undefined;
    viewerDeviceId?: string | undefined;
    viewerPlatform?: string | undefined;
    viewerAddress?: string | undefined;
    createdAt: number;
    /** Set while the host's signaling connection is temporarily detached. */
    detachedAt?: number | undefined;
}

export interface ViewerMetadata {
    name?: string | undefined;
    deviceId?: string | undefined;
    platform?: string | undefined;
    address?: string | undefined;
}

export interface DisconnectEvents {
    hostLeft: Array<{ sessionId: string; viewerId: string | null }>;
    viewerLeft: Array<{ sessionId: string; hostId: string }>;
}

export class SessionManager {
    private sessions = new Map<string, Session>();

    public createSession(
        hostConnectionId: string,
        deviceId: string,
        hostName?: string,
        hostPlatform?: string,
        hostPublicKey?: string,
        requestedSessionId?: string
    ): Session {
        const canResume = typeof requestedSessionId === 'string'
            && /^[0-9a-fA-F-]{36}$/.test(requestedSessionId)
            && !this.sessions.has(requestedSessionId);
        const sessionId = canResume ? requestedSessionId : crypto.randomUUID();
        const session: Session = {
            id: sessionId,
            hostId: hostConnectionId,
            deviceId: deviceId,
            hostName,
            hostPlatform,
            hostPublicKey,
            viewerId: null,
            createdAt: Date.now()
        };
        this.sessions.set(sessionId, session);
        return session;
    }

    public getSession(sessionId: string): Session | undefined {
        return this.sessions.get(sessionId);
    }

    /**
     * Reattach a reconnecting host to an existing detached session while
     * preserving the viewer slot (and therefore SDP/ICE restart routing).
     */
    public resumeSession(
        sessionId: string,
        newHostConnectionId: string,
        hostName?: string,
        hostPlatform?: string,
        hostPublicKey?: string
    ): Session | null {
        const session = this.sessions.get(sessionId);
        if (!session) return null;
        session.hostId = newHostConnectionId;
        session.hostName = hostName ?? session.hostName;
        session.hostPlatform = hostPlatform ?? session.hostPlatform;
        session.hostPublicKey = hostPublicKey ?? session.hostPublicKey;
        session.detachedAt = undefined;
        session.createdAt = Date.now();
        return session;
    }

    public joinSession(
        sessionId: string,
        viewerConnectionId: string,
        viewer?: ViewerMetadata
    ): boolean {
        const session = this.sessions.get(sessionId);
        if (!session) return false;
        // Allow the same viewer connection to refresh its metadata, but never
        // let a second viewer displace an active one.
        if (session.viewerId && session.viewerId !== viewerConnectionId) {
            return false;
        }
        session.viewerId = viewerConnectionId;
        if (viewer) {
            session.viewerName = viewer.name;
            session.viewerDeviceId = viewer.deviceId;
            session.viewerPlatform = viewer.platform;
            session.viewerAddress = viewer.address;
        }
        return true;
    }

    public clearViewer(sessionId: string, viewerConnectionId: string): boolean {
        const session = this.sessions.get(sessionId);
        if (session && session.viewerId === viewerConnectionId) {
            session.viewerId = null;
            session.viewerName = undefined;
            session.viewerDeviceId = undefined;
            session.viewerPlatform = undefined;
            session.viewerAddress = undefined;
            return true;
        }
        return false;
    }

    public removeSession(sessionId: string): void {
        this.sessions.delete(sessionId);
    }

    /**
     * Remove/close the role held by a disconnected connection. A viewer
     * disconnect only releases the viewer slot; it must NOT delete the host's
     * session. Returns the affected sessions so the controller can notify the
     * remaining peer.
     */
    public handleDisconnect(connectionId: string): DisconnectEvents {
        const events: DisconnectEvents = { hostLeft: [], viewerLeft: [] };
        for (const [sessionId, session] of Array.from(this.sessions.entries())) {
            if (session.hostId === connectionId) {
                events.hostLeft.push({ sessionId, viewerId: session.viewerId });
                if (session.viewerId) {
                    // Keep the session record + viewer association for a short
                    // reconnect grace window so a reconnecting host can resume
                    // the same signaling route and continue an active P2P call.
                    session.detachedAt = Date.now();
                } else {
                    this.sessions.delete(sessionId);
                }
            } else if (session.viewerId === connectionId) {
                events.viewerLeft.push({ sessionId, hostId: session.hostId });
                session.viewerId = null;
                session.viewerName = undefined;
                session.viewerDeviceId = undefined;
                session.viewerPlatform = undefined;
                session.viewerAddress = undefined;
            }
        }
        return events;
    }

    public removeSessionByConnectionId(connectionId: string): string[] {
        const events = this.handleDisconnect(connectionId);
        return [
            ...events.hostLeft.map(e => e.sessionId),
            ...events.viewerLeft.map(e => e.sessionId),
        ];
    }

    public getAllSessions(): Map<string, Session> {
        return this.sessions;
    }
}
