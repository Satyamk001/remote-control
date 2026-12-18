import { SessionManager } from '../src/SessionManager';
import { ConnectionManager } from '../src/ConnectionManager';
import { SignalingController } from '../src/SignalingController';
import { MessageValidator } from '../src/MessageValidator';
import { SessionExpiryManager } from '../src/SessionExpiryManager';

describe('Signaling Server Tests', () => {
    let sessionManager: SessionManager;
    let connectionManager: ConnectionManager;
    let controller: SignalingController;

    beforeEach(() => {
        sessionManager = new SessionManager();
        connectionManager = new ConnectionManager();
        controller = new SignalingController(sessionManager, connectionManager);
        
        // Mock sendMessage so we can observe behavior
        connectionManager.sendMessage = jest.fn();
    });

    test('should validate correct messages', () => {
        const raw = '{"type":"register_host","deviceId":"ABCD-EF12","name":"Workstation","platform":"Windows"}';
        const msg = MessageValidator.validate(raw);
        expect(msg).not.toBeNull();
        expect(msg?.type).toBe('register_host');
    });

    test('should reject malformed messages', () => {
        expect(MessageValidator.validate('not json')).toBeNull();
        expect(MessageValidator.validate('{"random":"field"}')).toBeNull();
        expect(MessageValidator.validate('{"type":"join_session"}')).toBeNull(); // Missing sessionId
    });

    test('should create session on register_host with host name and platform', () => {
        controller.handleMessage('host-conn-1', {
            type: 'register_host',
            deviceId: 'ABCD-EF12',
            name: 'Workstation',
            platform: 'Windows'
        });
        
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('host-conn-1', expect.objectContaining({
            type: 'host_registered',
            sessionId: expect.any(String)
        }));
        
        const sessions = sessionManager.getAllSessions();
        expect(sessions.size).toBe(1);
        const session = Array.from(sessions.values())[0];
        expect(session.hostName).toBe('Workstation');
        expect(session.hostPlatform).toBe('Windows');
    });

    test('hosts_list exposes host name and platform', () => {
        controller.handleMessage('host-conn-1', {
            type: 'register_host',
            deviceId: 'ABCD-EF12',
            name: 'Workstation',
            platform: 'Windows'
        });
        (connectionManager.sendMessage as jest.Mock).mockClear();

        controller.handleMessage('viewer-conn-1', { type: 'get_hosts' });
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('viewer-conn-1', expect.objectContaining({
            type: 'hosts_list',
            hosts: [expect.objectContaining({
                deviceId: 'ABCD-EF12',
                name: 'Workstation',
                platform: 'Windows'
            })]
        }));
    });

    test('should allow viewer to join and route SDP', () => {
        const session = sessionManager.createSession('host-conn-1', 'ABCD-EF12');
        
        controller.handleMessage('viewer-conn-1', { type: 'join_session', sessionId: session.id });
        expect(session.viewerId).toBe('viewer-conn-1');
        
        // Host should be notified (mock behavior assumed in controller)
        // Check SDP routing
        controller.handleMessage('host-conn-1', { type: 'sdp_offer', sessionId: session.id, sdp: 'fake-sdp' });
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('viewer-conn-1', {
            type: 'sdp_offer',
            sessionId: session.id,
            sdp: 'fake-sdp'
        });
    });

    test('relays viewer identity to host on sdp_offer', () => {
        const session = sessionManager.createSession('host-conn-1', 'ABCD-EF12');
        controller.handleMessage('viewer-conn-1', {
            type: 'join_session',
            sessionId: session.id,
            deviceId: '1234-5678',
            name: 'Laptop',
            platform: 'Linux'
        }, '10.0.0.7');
        (connectionManager.sendMessage as jest.Mock).mockClear();

        controller.handleMessage('viewer-conn-1', {
            type: 'sdp_offer',
            sessionId: session.id,
            sdp: 'fake-sdp'
        });

        expect(connectionManager.sendMessage).toHaveBeenCalledWith('host-conn-1', expect.objectContaining({
            type: 'sdp_offer',
            sessionId: session.id,
            sdp: 'fake-sdp',
            viewerName: 'Laptop',
            viewerDeviceId: '1234-5678',
            viewerPlatform: 'Linux',
            viewerAddress: '10.0.0.7'
        }));
    });

    test('should expire old sessions', () => {
        const expiryManager = new SessionExpiryManager(sessionManager, connectionManager, 100); // 100ms
        const session = sessionManager.createSession('host-conn-1', 'ABCD-EF12');
        
        // Artificially age the session
        session.createdAt = Date.now() - 200;
        
        (expiryManager as any).checkExpirations();
        expect(sessionManager.getSession(session.id)).toBeUndefined();
    });

    test('relays signed viewerAuth and hostAuth proofs untouched', () => {
        const session = sessionManager.createSession('host-conn-1', 'ABCD-EF12');
        controller.handleMessage('viewer-conn-1', { type: 'join_session', sessionId: session.id });
        (connectionManager.sendMessage as jest.Mock).mockClear();

        const viewerAuth = { sessionId: session.id, deviceId: '1234-5678', signature: 'deadbeef' };
        controller.handleMessage('viewer-conn-1', {
            type: 'sdp_offer',
            sessionId: session.id,
            sdp: 'offer-sdp',
            viewerAuth
        });
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('host-conn-1', expect.objectContaining({
            type: 'sdp_offer',
            viewerAuth
        }));

        (connectionManager.sendMessage as jest.Mock).mockClear();
        const hostAuth = { sessionId: session.id, deviceId: 'ABCD-EF12', signature: 'cafebabe' };
        controller.handleMessage('host-conn-1', {
            type: 'sdp_answer',
            sessionId: session.id,
            sdp: 'answer-sdp',
            hostAuth
        });
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('viewer-conn-1', expect.objectContaining({
            type: 'sdp_answer',
            hostAuth
        }));
    });

    test('host rejection is relayed to the viewer and releases the viewer slot', () => {
        const session = sessionManager.createSession('host-conn-1', 'ABCD-EF12');
        controller.handleMessage('viewer-conn-1', { type: 'join_session', sessionId: session.id });
        (connectionManager.sendMessage as jest.Mock).mockClear();

        controller.handleMessage('host-conn-1', {
            type: 'session_rejected',
            sessionId: session.id,
            reason: 'No thanks'
        });

        expect(connectionManager.sendMessage).toHaveBeenCalledWith('viewer-conn-1', expect.objectContaining({
            type: 'session_rejected',
            sessionId: session.id,
            reason: 'No thanks'
        }));
        expect(sessionManager.getSession(session.id)?.viewerId).toBeNull();
    });

    test('viewer disconnect releases only the viewer slot and keeps the host session', () => {
        const session = sessionManager.createSession('host-conn-1', 'ABCD-EF12');
        controller.handleMessage('viewer-conn-1', { type: 'join_session', sessionId: session.id });
        (connectionManager.sendMessage as jest.Mock).mockClear();

        controller.handleDisconnect('viewer-conn-1');

        const remaining = sessionManager.getSession(session.id);
        expect(remaining).toBeDefined();
        expect(remaining?.viewerId).toBeNull();
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('host-conn-1', {
            type: 'viewer_left',
            sessionId: session.id
        });
    });

    test('host disconnect with a viewer keeps a detached session and notifies the viewer', () => {
        const session = sessionManager.createSession('host-conn-1', 'ABCD-EF12');
        controller.handleMessage('viewer-conn-1', { type: 'join_session', sessionId: session.id });
        (connectionManager.sendMessage as jest.Mock).mockClear();

        controller.handleDisconnect('host-conn-1');

        expect(sessionManager.getSession(session.id)).toBeDefined();
        expect(sessionManager.getSession(session.id)?.detachedAt).toBeDefined();
        expect(sessionManager.getSession(session.id)?.viewerId).toBe('viewer-conn-1');
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('viewer-conn-1', expect.objectContaining({
            type: 'peer_disconnected',
            sessionId: session.id
        }));

        // Detached sessions are hidden from the hosts list.
        (connectionManager.sendMessage as jest.Mock).mockClear();
        controller.handleMessage('viewer-conn-2', { type: 'get_hosts' });
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('viewer-conn-2', {
            type: 'hosts_list',
            hosts: []
        });
    });

    test('reconnecting host resumes detached session and keeps viewer routing', () => {
        const session = sessionManager.createSession('host-conn-old', 'ABCD-EF12');
        controller.handleMessage('viewer-conn-1', { type: 'join_session', sessionId: session.id });
        controller.handleDisconnect('host-conn-old');
        (connectionManager.sendMessage as jest.Mock).mockClear();

        controller.handleMessage('host-conn-new', {
            type: 'register_host',
            deviceId: 'ABCD-EF12',
            sessionId: session.id
        });

        const resumed = sessionManager.getSession(session.id);
        expect(resumed?.hostId).toBe('host-conn-new');
        expect(resumed?.viewerId).toBe('viewer-conn-1');
        expect(resumed?.detachedAt).toBeUndefined();
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('host-conn-new', expect.objectContaining({
            type: 'host_registered',
            sessionId: session.id
        }));

        // Viewer ICE-restart offer now routes to the new host connection.
        (connectionManager.sendMessage as jest.Mock).mockClear();
        controller.handleMessage('viewer-conn-1', {
            type: 'sdp_offer',
            sessionId: session.id,
            sdp: 'restart-offer'
        });
        expect(connectionManager.sendMessage).toHaveBeenCalledWith('host-conn-new', expect.objectContaining({
            type: 'sdp_offer',
            sessionId: session.id,
            sdp: 'restart-offer'
        }));
    });

    test('register_host cannot hijack a session whose host connection is still live', () => {
        const session = sessionManager.createSession('host-conn-live', 'ABCD-EF12');
        connectionManager.addConnection('host-conn-live', { readyState: 1, send: jest.fn() } as any);
        (connectionManager.sendMessage as jest.Mock).mockClear();

        controller.handleMessage('attacker-conn', {
            type: 'register_host',
            deviceId: 'ABCD-EF12',
            sessionId: session.id
        });

        expect(session.hostId).toBe('host-conn-live');
        const call = (connectionManager.sendMessage as jest.Mock).mock.calls.find(
            ([target]) => target === 'attacker-conn'
        );
        expect(call?.[1]?.sessionId).not.toBe(session.id);
    });

    test('validator accepts session_rejected only with a sessionId', () => {
        expect(MessageValidator.validate('{"type":"session_rejected","sessionId":"abc"}')).not.toBeNull();
        expect(MessageValidator.validate('{"type":"session_rejected"}')).toBeNull();
    });

    test('reconnecting host can resume its previous session id when free', () => {
        const first = sessionManager.createSession('host-conn-1', 'ABCD-EF12');
        sessionManager.removeSession(first.id);

        const resumed = sessionManager.createSession('host-conn-2', 'ABCD-EF12', undefined, undefined, undefined, first.id);
        expect(resumed.id).toBe(first.id);

        // An already-occupied session id must never be hijacked.
        const other = sessionManager.createSession('host-conn-3', 'OTHER', undefined, undefined, undefined, first.id);
        expect(other.id).not.toBe(first.id);
    });
});
