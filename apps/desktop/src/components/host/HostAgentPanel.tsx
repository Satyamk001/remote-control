import { useState, useEffect } from "react";
import { invoke } from "@/lib/ipc";
import { Button } from "../ui/button";
import { Badge } from "../ui/badge";
import { GlowCard } from "../ui/glow-card";
import { HyperText } from "../ui/hyper-text";
import { 
  ShieldAlert, 
  Activity, 
  Copy, 
  Check, 
  Radio, 
  ShieldCheck, 
  Cpu,
  Lock,
  Unlock,
  Laptop,
  Monitor,
  Trash2,
  KeyRound
} from "lucide-react";
import { motion, AnimatePresence } from "framer-motion";

interface HostPermissions {
  screen: boolean;
  mouse: boolean;
  keyboard: boolean;
  clipboard: boolean;
  files: boolean;
  audio: boolean;
}

interface TrustedDevice {
  device_id: string;
  name: string;
  platform: string;
  public_key: string;
  added_at: number;
}

interface HostStatus {
  state: "idle" | "awaiting_approval" | "active";
  reconnecting?: boolean;
  client_name?: string;
  client_device_id?: string;
  client_platform?: string;
  client_address?: string;
  client_verified?: boolean;
  client_public_key?: string;
  permissions?: HostPermissions;
  duration?: string;
  network?: string;
  fps?: number;
  bitrate?: string;
  latency?: string;
}

const DEFAULT_PERMISSIONS: HostPermissions = {
  screen: true,
  mouse: true,
  keyboard: true,
  clipboard: true,
  files: true,
  audio: true,
};

const PERMISSION_LABELS: Array<{ key: keyof HostPermissions; label: string }> = [
  { key: "screen", label: "Display" },
  { key: "mouse", label: "Mouse" },
  { key: "keyboard", label: "Keyboard" },
  { key: "clipboard", label: "Clipboard" },
  { key: "files", label: "Files" },
  { key: "audio", label: "Audio" },
];

export function HostAgentPanel() {
  const [deviceId, setDeviceId] = useState("Loading...");
  const [status, setStatus] = useState<HostStatus>({ state: "idle" });
  const [copied, setCopied] = useState(false);
  const [autoAccept, setAutoAccept] = useState(false);
  const [permissions, setPermissions] = useState<HostPermissions>(DEFAULT_PERMISSIONS);
  const [rememberDevice, setRememberDevice] = useState(false);
  const [trustedDevices, setTrustedDevices] = useState<TrustedDevice[]>([]);

  const refreshTrustedDevices = () => {
    invoke<TrustedDevice[]>("get_trusted_devices")
      .then((devices) => setTrustedDevices(Array.isArray(devices) ? devices : []))
      .catch(console.error);
  };

  useEffect(() => {
    invoke<string>("get_local_device_id").then(setDeviceId).catch(console.error);
    invoke<boolean>("get_auto_accept").then(setAutoAccept).catch(console.error);
    refreshTrustedDevices();

    const interval = setInterval(() => {
      invoke<HostStatus>("get_host_session_status")
        .then((next) => {
          setStatus(next);
          // Reset approval-only controls once the request leaves the pending state.
          if (next.state !== "awaiting_approval") {
            setRememberDevice(false);
          }
        })
        .catch(console.error);
    }, 1000);
    return () => clearInterval(interval);
  }, []);

  const handleCopy = () => {
    navigator.clipboard.writeText(deviceId);
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  };

  const handleApprove = (allow: boolean) => {
    invoke("approve_connection", {
      allowed: allow,
      permissions: allow ? { ...permissions, terminal: false } : null,
      remember: allow ? rememberDevice : false,
    })
      .then(() => {
        if (allow) {
          setRememberDevice(false);
          refreshTrustedDevices();
        }
      })
      .catch(console.error);
  };

  const handleRemoveTrusted = (publicKey: string) => {
    invoke("remove_trusted_device", { publicKey })
      .then(() => refreshTrustedDevices())
      .catch(console.error);
  };

  const handleDisconnect = () => {
    invoke("terminate_host_session").catch(console.error);
  };

  const toggleAutoAccept = () => {
    const nextState = !autoAccept;
    invoke("toggle_auto_accept", { enabled: nextState })
      .then(() => setAutoAccept(nextState))
      .catch(console.error);
  };

  return (
    <div className="p-4 sm:p-6 lg:p-8 space-y-6 max-w-5xl mx-auto">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border/40 pb-5">
        <div className="flex items-center gap-3 min-w-0">
          <HyperText text="HOST AGENT" className="text-xl sm:text-2xl font-bold tracking-tight text-foreground" />
          <Badge 
            variant="outline" 
            className={`gap-1.5 px-2.5 py-0.5 text-xs font-semibold ${
              status.state === "active" 
                ? "bg-red-500/15 text-red-400 border-red-500/30" 
                : status.state === "awaiting_approval"
                ? "bg-amber-500/15 text-amber-400 border-amber-500/30"
                : "bg-emerald-500/15 text-emerald-400 border-emerald-500/30"
            }`}
          >
            <span className={`w-2 h-2 rounded-full ${
              status.state === "active" 
                ? "bg-red-500 animate-pulse" 
                : status.state === "awaiting_approval"
                ? "bg-amber-500 animate-ping"
                : "bg-emerald-500 animate-pulse"
            }`} />
            {status.state === "active" ? "Active" : status.state === "awaiting_approval" ? "Request Pending" : "Listening"}
          </Badge>
        </div>

        <div className="flex items-center gap-1.5 text-xs text-muted-foreground bg-secondary/30 border border-border/30 px-2.5 py-1 rounded-full">
          <Radio className="h-3 w-3 text-emerald-400 animate-pulse" />
          <span className="font-mono text-[11px]">Signaling Live</span>
        </div>
      </div>

      {/* Device ID Card */}
      <div className="rounded-2xl border border-border/40 bg-card/30 p-5 backdrop-blur-sm">
        <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
          <div className="space-y-1 min-w-0 flex-1">
            <div className="flex items-center gap-1.5 text-[11px] font-semibold text-muted-foreground uppercase tracking-wider">
              <ShieldCheck className="h-3.5 w-3.5 text-primary shrink-0" />
              <span>Your Device ID</span>
            </div>
            <div className="font-mono text-base sm:text-lg font-bold tracking-[0.15em] text-foreground select-all bg-background/60 px-3 py-1.5 rounded-md border border-border/40 leading-relaxed">
              {deviceId}
            </div>
          </div>

          <Button
            onClick={handleCopy}
            variant={copied ? "default" : "secondary"}
            className="gap-2 text-xs font-medium h-9 px-3.5 active:scale-95 transition-all self-start sm:self-center shrink-0"
          >
            {copied ? (
              <>
                <Check className="h-3.5 w-3.5 text-emerald-400" />
                <span>Copied</span>
              </>
            ) : (
              <>
                <Copy className="h-3.5 w-3.5" />
                <span>Copy ID</span>
              </>
            )}
          </Button>
        </div>

        <div className="mt-4 pt-4 border-t border-border/30 flex flex-wrap items-center justify-between gap-3">
          <div className="space-y-0.5 min-w-0 flex-1">
            <h4 className="text-sm font-semibold text-foreground">Unattended Access</h4>
            <p className="text-[11px] text-muted-foreground">
              When ON, requests from trusted devices are accepted automatically. All other devices still require approval.
            </p>
            {trustedDevices.length > 0 && !autoAccept && (
              <p className="text-[11px] text-amber-400/90">
                {trustedDevices.length} trusted {trustedDevices.length === 1 ? "device is" : "devices are"} saved, but auto-accept is OFF — they will still need approval.
              </p>
            )}
          </div>
          <Button
            variant={autoAccept ? "default" : "outline"}
            size="sm"
            onClick={toggleAutoAccept}
            className={`h-8 gap-2 text-xs font-medium transition-all shrink-0 ${autoAccept ? "bg-amber-500 hover:bg-amber-600 text-black border-none" : "border-border/60 hover:bg-secondary/60 text-muted-foreground"}`}
          >
            {autoAccept ? <Unlock className="w-3.5 h-3.5" /> : <Lock className="w-3.5 h-3.5" />}
            {autoAccept ? "Trusted Auto-Accept: ON" : "Trusted Auto-Accept: OFF"}
          </Button>
        </div>
      </div>

      {/* Trusted Devices */}
      <div className="rounded-2xl border border-border/40 bg-card/30 p-5 backdrop-blur-sm">
        <div className="flex items-center justify-between gap-3 mb-3">
          <div className="flex items-center gap-1.5 text-[11px] font-semibold text-muted-foreground uppercase tracking-wider">
            <KeyRound className="h-3.5 w-3.5 text-primary" />
            <span>Trusted Devices</span>
          </div>
          <span className="text-[10px] text-muted-foreground">{trustedDevices.length} remembered</span>
        </div>
        {trustedDevices.length === 0 ? (
          <p className="text-[11px] text-muted-foreground">
            No trusted devices yet. Approve a request with “Remember this PC” to save a verified device, then turn on Trusted Auto-Accept to let saved devices connect without a prompt.
          </p>
        ) : (
          <div className="space-y-2">
            {trustedDevices.map((device) => (
              <div
                key={device.public_key}
                className="flex items-center justify-between gap-3 bg-background/40 border border-border/30 rounded-lg px-3 py-2"
              >
                <div className="min-w-0 flex-1">
                  <p className="text-xs font-semibold text-foreground truncate">{device.name}</p>
                  <p className="text-[10px] font-mono text-muted-foreground truncate">
                    {[device.device_id, device.platform].filter(Boolean).join(" · ")}
                  </p>
                  <p className="text-[10px] font-mono text-muted-foreground/70 truncate" title={device.public_key}>
                    key {device.public_key.slice(0, 16)}…
                  </p>
                </div>
                <Button
                  variant="ghost"
                  size="icon"
                  className="h-8 w-8 text-muted-foreground hover:text-destructive hover:bg-destructive/10 shrink-0"
                  onClick={() => handleRemoveTrusted(device.public_key)}
                  title="Revoke trusted device"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                </Button>
              </div>
            ))}
          </div>
        )}
      </div>

      {/* Dynamic State Display */}
      <AnimatePresence mode="wait">
        {/* Incoming Connection State */}
        {status.state === "awaiting_approval" && (
          <motion.div
            key="awaiting_approval"
            initial={{ opacity: 0, scale: 0.97 }}
            animate={{ opacity: 1, scale: 1 }}
            exit={{ opacity: 0, scale: 0.97 }}
            transition={{ duration: 0.2 }}
          >
            <GlowCard accentColor="#eab308" className="w-full h-auto min-h-[220px]" showRay={false}>
              <div className="flex items-center justify-between gap-3 mb-3">
                <div className="flex items-center gap-2 text-amber-400">
                  <ShieldAlert className="h-5 w-5" />
                  <h3 className="text-lg font-bold text-foreground">Connection Request</h3>
                </div>
                <Badge variant="outline" className="bg-amber-500/10 text-amber-400 border-amber-500/30 text-[10px] px-2 py-0">
                  Pending
                </Badge>
              </div>

              <div className="bg-secondary/30 border border-border/30 rounded-lg p-3 mb-4 text-xs">
                <div className="flex items-start gap-3">
                  <div className="h-9 w-9 rounded-lg bg-amber-500/10 border border-amber-500/25 flex items-center justify-center shrink-0">
                    <Laptop className="h-4 w-4 text-amber-400" />
                  </div>
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <p className="text-sm font-bold text-foreground break-words">
                        {status.client_name || "Unknown PC"}
                      </p>
                      {status.client_verified && (
                        <Badge variant="outline" className="gap-1 bg-emerald-500/10 text-emerald-400 border-emerald-500/30 text-[10px] px-1.5 py-0">
                          <ShieldCheck className="h-3 w-3" />
                          Verified
                        </Badge>
                      )}
                    </div>
                    <p className="text-[11px] text-muted-foreground mt-0.5">
                      is requesting remote control of this PC.
                    </p>
                  </div>
                </div>

                <div className="mt-3 pt-3 border-t border-border/30 grid grid-cols-1 sm:grid-cols-2 gap-2 text-[11px]">
                  <div className="flex items-center justify-between gap-2 bg-background/40 border border-border/30 rounded-md px-2.5 py-1.5 min-w-0">
                    <span className="text-[10px] text-muted-foreground uppercase tracking-wider shrink-0">Device ID</span>
                    <span className="font-mono font-semibold text-foreground truncate">
                      {status.client_device_id || "Unknown"}
                    </span>
                  </div>
                  <div className="flex items-center justify-between gap-2 bg-background/40 border border-border/30 rounded-md px-2.5 py-1.5 min-w-0">
                    <span className="text-[10px] text-muted-foreground uppercase tracking-wider shrink-0 flex items-center gap-1">
                      <Monitor className="h-3 w-3" />
                      Platform
                    </span>
                    <span className="font-semibold text-foreground truncate">
                      {status.client_platform || "Unknown"}
                    </span>
                  </div>
                  {status.client_address && (
                    <div className="flex items-center justify-between gap-2 bg-background/40 border border-border/30 rounded-md px-2.5 py-1.5 min-w-0 sm:col-span-2">
                      <span className="text-[10px] text-muted-foreground uppercase tracking-wider shrink-0">Address</span>
                      <span className="font-mono font-semibold text-foreground truncate">
                        {status.client_address}
                      </span>
                    </div>
                  )}
                  {status.client_public_key && (
                    <div className="flex items-center justify-between gap-2 bg-background/40 border border-border/30 rounded-md px-2.5 py-1.5 min-w-0 sm:col-span-2">
                      <span className="text-[10px] text-muted-foreground uppercase tracking-wider shrink-0">Key Fingerprint</span>
                      <span className="font-mono font-semibold text-foreground truncate" title={status.client_public_key}>
                        {status.client_public_key.slice(0, 16)}…
                      </span>
                    </div>
                  )}
                </div>

                <div className="mt-3 pt-3 border-t border-border/30">
                  <p className="text-[10px] text-muted-foreground uppercase tracking-wider mb-2">
                    Grant Permissions
                  </p>
                  <div className="grid grid-cols-2 sm:grid-cols-3 gap-2">
                    {PERMISSION_LABELS.map(({ key, label }) => (
                      <label
                        key={key}
                        className="flex items-center gap-2 bg-background/40 border border-border/30 rounded-md px-2.5 py-1.5 cursor-pointer select-none"
                      >
                        <input
                          type="checkbox"
                          checked={permissions[key]}
                          onChange={(e) =>
                            setPermissions((prev) => ({ ...prev, [key]: e.target.checked }))
                          }
                          className="accent-amber-500 h-3.5 w-3.5"
                        />
                        <span className="text-[11px] text-foreground/90">{label}</span>
                      </label>
                    ))}
                  </div>
                </div>

                <label className="mt-3 pt-2 border-t border-border/30 flex items-start gap-2 cursor-pointer select-none">
                  <input
                    type="checkbox"
                    checked={rememberDevice}
                    onChange={(e) => setRememberDevice(e.target.checked)}
                    className="accent-emerald-500 h-3.5 w-3.5 mt-0.5"
                  />
                  <span className="text-[11px] text-muted-foreground">
                    <span className="font-semibold text-foreground">Remember this PC</span> — add this verified key to trusted devices. Auto-accept also requires “Trusted Auto-Accept” to be ON.
                  </span>
                </label>
              </div>

              <div className="flex gap-2.5 mt-auto">
                <Button 
                  onClick={() => handleApprove(true)} 
                  disabled={!permissions.screen}
                  className="bg-amber-500 hover:bg-amber-600 text-black font-semibold flex-1 h-9 text-xs active:scale-95 disabled:opacity-50"
                >
                  Approve Access
                </Button>
                <Button 
                  variant="outline" 
                  onClick={() => handleApprove(false)} 
                  className="flex-1 border-border/60 hover:bg-destructive/10 hover:text-destructive h-9 text-xs active:scale-95"
                >
                  Reject
                </Button>
              </div>
            </GlowCard>
          </motion.div>
        )}

        {/* Active Session Telemetry */}
        {status.state === "active" && (
          <motion.div
            key="active_session"
            initial={{ opacity: 0, scale: 0.97 }}
            animate={{ opacity: 1, scale: 1 }}
            exit={{ opacity: 0, scale: 0.97 }}
            transition={{ duration: 0.2 }}
          >
            <GlowCard accentColor="#ef4444" className="w-full h-auto min-h-[240px]" showRay={true}>
              <div className="flex items-center justify-between gap-3 mb-4">
                <div className="flex items-center gap-2 text-red-500">
                  <Activity className="h-5 w-5 animate-pulse" />
                  <h3 className="text-lg font-bold text-foreground">Session Active</h3>
                </div>
                <Badge variant="destructive" className="animate-pulse px-2 py-0 text-[10px]">
                  Streaming
                </Badge>
              </div>

              <div className="grid grid-cols-2 sm:grid-cols-4 gap-3 mb-4">
                <div className="bg-secondary/30 border border-border/30 rounded-lg p-2.5 min-w-0">
                  <span className="text-[10px] text-muted-foreground uppercase tracking-wider flex items-center gap-1">
                    Peer
                    {status.client_verified && <ShieldCheck className="h-3 w-3 text-emerald-400" />}
                  </span>
                  <span className="font-semibold text-xs text-foreground truncate block" title={status.client_name}>
                    {status.client_name || "Connected"}
                  </span>
                  {(status.client_device_id || status.client_platform) && (
                    <span className="text-[10px] font-mono text-muted-foreground truncate block mt-0.5">
                      {[status.client_device_id, status.client_platform].filter(Boolean).join(" · ")}
                    </span>
                  )}
                  {status.client_address && (
                    <span className="text-[10px] font-mono text-muted-foreground/80 truncate block" title={status.client_address}>
                      {status.client_address}
                    </span>
                  )}
                </div>

                <div className="bg-secondary/30 border border-border/30 rounded-lg p-2.5">
                  <span className="text-[10px] text-muted-foreground uppercase tracking-wider block">Time</span>
                  <span className="font-semibold text-xs font-mono text-foreground block">{status.duration || "00:00"}</span>
                </div>

                <div className="bg-secondary/30 border border-border/30 rounded-lg p-2.5">
                  <span className="text-[10px] text-muted-foreground uppercase tracking-wider block">FPS</span>
                  <span className="font-semibold text-xs font-mono text-foreground block">{status.fps || 60} FPS</span>
                </div>

                <div className="bg-secondary/30 border border-border/30 rounded-lg p-2.5">
                  <span className="text-[10px] text-muted-foreground uppercase tracking-wider block">Latency</span>
                  <span className="font-semibold text-xs font-mono text-emerald-400 block">{status.latency || "< 35ms"}</span>
                </div>
              </div>

              <Button 
                variant="destructive" 
                className="w-full text-xs font-semibold py-2.5 h-auto bg-red-600 hover:bg-red-700 active:scale-98 transition-all" 
                onClick={handleDisconnect}
              >
                Disconnect Session
              </Button>
            </GlowCard>
          </motion.div>
        )}

        {/* Idle Readiness State */}
        {status.state === "idle" && (
          <motion.div
            key="idle_state"
            initial={{ opacity: 0 }}
            animate={{ opacity: 1 }}
            exit={{ opacity: 0 }}
            className="rounded-2xl border border-border/40 bg-card/20 p-5 space-y-4"
          >
            <div className="flex items-center gap-2 text-foreground font-semibold text-xs uppercase tracking-wider">
              <Cpu className="h-4 w-4 text-primary" />
              <span>Engine Status</span>
            </div>

            <div className="grid sm:grid-cols-3 gap-3">
              <div className="p-3 rounded-lg bg-secondary/20 border border-border/30">
                <span className="text-xs font-semibold text-foreground flex items-center gap-1.5">
                  <span className="w-1.5 h-1.5 rounded-full bg-emerald-400" />
                  DXGI Capture
                </span>
                <span className="text-[11px] text-muted-foreground mt-0.5 block">Zero-Copy VRAM</span>
              </div>

              <div className="p-3 rounded-lg bg-secondary/20 border border-border/30">
                <span className="text-xs font-semibold text-foreground flex items-center gap-1.5">
                  <span className="w-1.5 h-1.5 rounded-full bg-emerald-400" />
                  Input Dispatch
                </span>
                <span className="text-[11px] text-muted-foreground mt-0.5 block">Win32 Hook API</span>
              </div>

              <div className="p-3 rounded-lg bg-secondary/20 border border-border/30">
                <span className="text-xs font-semibold text-foreground flex items-center gap-1.5">
                  <span className="w-1.5 h-1.5 rounded-full bg-emerald-400" />
                  Audio Loopback
                </span>
                <span className="text-[11px] text-muted-foreground mt-0.5 block">WASAPI Stream</span>
              </div>
            </div>
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}
