import { SessionManager } from './SessionManager';
import { ConnectionManager } from './ConnectionManager';

export class SessionExpiryManager {
    private intervalId: NodeJS.Timeout | null = null;
    
    constructor(
        private sessionManager: SessionManager,
        private connectionManager: ConnectionManager,
        private expiryThresholdMs: number = 1000 * 60 * 60 // 1 hour
    ) {}

    public start(): void {
        this.intervalId = setInterval(() => this.checkExpirations(), 60000);
    }

    public stop(): void {
        if (this.intervalId) {
            clearInterval(this.intervalId);
        }
    }

    private checkExpirations(): void {
        const now = Date.now();
        const sessions = this.sessionManager.getAllSessions();
        
        for (const [id, session] of sessions.entries()) {
            // A live signaling connection keeps its session valid regardless of
            // age (long P2P sessions must not disappear from discovery after an
            // hour). Detached sessions (host reconnecting) expire after a short
            // grace window; other abandoned sessions use the normal threshold.
            const hostConnection = this.connectionManager.getConnection(session.hostId);
            if (!hostConnection) {
                if (session.detachedAt !== undefined) {
                    if (now - session.detachedAt > 60_000) {
                        this.sessionManager.removeSession(id);
                    }
                } else if (now - session.createdAt > this.expiryThresholdMs) {
                    this.sessionManager.removeSession(id);
                }
            }
        }
    }
}
