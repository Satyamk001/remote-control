#!/usr/bin/env node
/**
 * Repeatable two-peer validation for Remote Control.
 *
 * Launches separate host and viewer instances (with independent identities and
 * WebView2 profiles), drives both through the WebView2 CDP endpoint, and checks:
 *   - peer discovery and verified host approval metadata
 *   - host rejection
 *   - restricted permissions (Keyboard/Files off) and file-transfer rejection ack
 *   - trusted-device + auto-accept flow and host-initiated termination
 *   - viewer disconnect and auto-accepted reconnect
 *   - successful file upload with host acknowledgment and SHA-256 match
 *   - live diagnostics/codec/resolution/FPS
 *
 * Usage:
 *   node scripts/validate-two-peer.mjs --start-signaling
 *   node scripts/validate-two-peer.mjs --signaling-url ws://192.168.1.50:8081
 */

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import net from "node:net";
import crypto from "node:crypto";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { createRequire } from "node:module";
import { parseArgs } from "node:util";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");
const signalingDir = path.join(repoRoot, "apps", "signaling-server");
const requireFromSignaling = createRequire(path.join(signalingDir, "package.json"));
const WebSocket = requireFromSignaling("ws");

const { values: args } = parseArgs({
  options: {
    "host-exe": { type: "string" },
    "viewer-exe": { type: "string" },
    "signaling-url": { type: "string", default: "ws://127.0.0.1:8081" },
    "start-signaling": { type: "boolean", default: false },
    "host-cdp-port": { type: "string", default: "9222" },
    "viewer-cdp-port": { type: "string", default: "9223" },
    "timeout-ms": { type: "string", default: "25000" },
    "upload-size-kb": { type: "string", default: "128" },
    "software-encoder": { type: "boolean", default: false },
    "keep-data": { type: "boolean", default: false },
    "keep-running": { type: "boolean", default: false },
    help: { type: "boolean", short: "h", default: false },
  },
});

if (args.help) {
  console.log(`Usage: node scripts/validate-two-peer.mjs [options]

Options:
  --host-exe <path>        Host executable (default: release_build/Remote Control.exe)
  --viewer-exe <path>      Viewer executable (default: same as --host-exe)
  --signaling-url <url>    Signaling endpoint (default: ws://127.0.0.1:8081)
  --start-signaling        Start the local ts-node signaling server for the run
  --host-cdp-port <port>   Host WebView2 debug port (default: 9222)
  --viewer-cdp-port <port> Viewer WebView2 debug port (default: 9223)
  --timeout-ms <ms>        Per-step timeout (default: 25000)
  --upload-size-kb <kb>    Test upload size (default: 128)
  --software-encoder       Force OpenH264 on host (REMOTE_CONTROL_DISABLE_HARDWARE_ENCODER=1)
  --keep-data              Keep temporary identities, logs, and downloaded test file
  --keep-running           Leave launched app processes running after validation
  -h, --help               Show this help
`);
  process.exit(0);
}

const hostExe = path.resolve(args["host-exe"] || path.join(repoRoot, "release_build", "Remote Control.exe"));
const viewerExe = path.resolve(args["viewer-exe"] || hostExe);
const signalingUrl = args["signaling-url"];
const hostCdpPort = Number(args["host-cdp-port"]);
const viewerCdpPort = Number(args["viewer-cdp-port"]);
const timeoutMs = Number(args["timeout-ms"]);
const uploadSizeKb = Number(args["upload-size-kb"]);
const keepData = args["keep-data"];
const keepRunning = args["keep-running"];
const runId = `${Date.now()}-${process.pid}`;

const startedAt = Date.now();
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const log = (msg) => console.log(`[${((Date.now() - startedAt) / 1000).toFixed(1).padStart(5)}s] ${msg}`);
const passed = [];
function assert(condition, message) {
  if (!condition) throw new Error(`Assertion failed: ${message}`);
  passed.push(message);
  log(`PASS  ${message}`);
}

const runDir = fs.mkdtempSync(path.join(os.tmpdir(), "rc-two-peer-"));
const hostDataDir = path.join(runDir, "host-data");
const viewerDataDir = path.join(runDir, "viewer-data");
const hostWvDir = path.join(runDir, "host-webview");
const viewerWvDir = path.join(runDir, "viewer-webview");
for (const dir of [hostDataDir, viewerDataDir, hostWvDir, viewerWvDir]) fs.mkdirSync(dir, { recursive: true });

let signalingProcess = null;
let hostProcess = null;
let viewerProcess = null;
let hostCdp = null;
let viewerCdp = null;
let success = false;
const createdUploads = [];

function tcpReachable(host, port, timeout = 800) {
  return new Promise((resolve) => {
    const socket = net.createConnection({ host, port });
    const done = (ok) => {
      socket.removeAllListeners();
      socket.destroy();
      resolve(ok);
    };
    socket.setTimeout(timeout, () => done(false));
    socket.once("connect", () => done(true));
    socket.once("error", () => done(false));
  });
}

function killTree(child) {
  if (!child || child.exitCode !== null) return;
  if (process.platform === "win32") {
    spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore" });
  } else {
    try { child.kill("SIGTERM"); } catch {}
  }
}

async function ensureSignaling() {
  const parsed = new URL(signalingUrl);
  const host = parsed.hostname === "localhost" ? "127.0.0.1" : parsed.hostname;
  const port = Number(parsed.port || (parsed.protocol === "wss:" ? 443 : 80));

  if (args["start-signaling"]) {
    if (fs.existsSync(path.join(signalingDir, "node_modules", "ts-node", "dist", "bin.js"))) {
      let output = "";
      signalingProcess = spawn(
        process.execPath,
        ["node_modules/ts-node/dist/bin.js", "src/index.ts"],
        {
          cwd: signalingDir,
          env: { ...process.env, PORT: String(port) },
          stdio: ["ignore", "pipe", "pipe"],
          windowsHide: true,
        },
      );
      signalingProcess.stdout.on("data", (d) => { output += d.toString(); });
      signalingProcess.stderr.on("data", (d) => { output += d.toString(); });
      const deadline = Date.now() + 20000;
      while (Date.now() < deadline) {
        if (await tcpReachable(host, port)) {
          log(`Started local signaling server on ${signalingUrl} (pid ${signalingProcess.pid})`);
          return;
        }
        await sleep(250);
      }
      throw new Error(`Local signaling server did not listen on ${signalingUrl}. Output:\n${output.slice(-1000)}`);
    }
    log("Signaling server dependencies missing; run `npm install` in apps/signaling-server. Falling back to existing server check.");
  }

  if (!(await tcpReachable(host, port))) {
    throw new Error(
      `No signaling server is reachable at ${signalingUrl}. ` +
      `Start one or pass --start-signaling for a local run.`,
    );
  }
  log(`Using existing signaling server at ${signalingUrl}`);
}

class CdpClient {
  constructor(label, port) {
    this.label = label;
    this.port = port;
    this.ws = null;
    this.nextId = 0;
    this.pending = new Map();
  }

  async connect() {
    const deadline = Date.now() + timeoutMs;
    let lastError = null;
    while (Date.now() < deadline) {
      try {
        const response = await fetch(`http://127.0.0.1:${this.port}/json`, {
          signal: AbortSignal.timeout(1500),
        });
        if (response.ok) {
          const targets = await response.json();
          const page = targets.find((t) => t.type === "page" && t.url.includes("tauri.localhost"))
            || targets.find((t) => t.type === "page");
          if (page) {
            await this.open(page.webSocketDebuggerUrl);
            await this.send("Runtime.enable");
            return;
          }
        }
      } catch (err) {
        lastError = err;
      }
      await sleep(250);
    }
    throw new Error(`Could not connect to ${this.label} CDP on port ${this.port}: ${lastError || "no page target"}`);
  }

  open(url) {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(url, { maxPayload: 128 * 1024 * 1024 });
      this.ws = ws;
      const onError = (err) => reject(err);
      ws.once("error", onError);
      ws.once("open", () => {
        ws.off("error", onError);
        ws.on("error", () => {});
        ws.on("message", (data) => {
          let message;
          try { message = JSON.parse(data.toString()); } catch { return; }
          if (!message.id || !this.pending.has(message.id)) return;
          const pending = this.pending.get(message.id);
          this.pending.delete(message.id);
          if (message.error) pending.reject(new Error(`${this.label} CDP error: ${JSON.stringify(message.error)}`));
          else pending.resolve(message);
        });
        ws.on("close", () => {
          for (const pending of this.pending.values()) pending.reject(new Error(`${this.label} CDP socket closed`));
          this.pending.clear();
        });
        resolve();
      });
    });
  }

  send(method, params = {}) {
    return new Promise((resolve, reject) => {
      if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
        reject(new Error(`${this.label} CDP socket is not open`));
        return;
      }
      const id = ++this.nextId;
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async eval(expression) {
    const message = await this.send("Runtime.evaluate", {
      expression,
      awaitPromise: true,
      returnByValue: true,
      userGesture: true,
    });
    if (message.result?.exceptionDetails) {
      const details = message.result.exceptionDetails;
      const description = details.exception?.description || details.text || JSON.stringify(details);
      throw new Error(`${this.label} eval failed: ${description}`);
    }
    return message.result?.result?.value;
  }

  async waitFor(expression, description, timeout = timeoutMs) {
    const deadline = Date.now() + timeout;
    let lastError = null;
    while (Date.now() < deadline) {
      try {
        const value = await this.eval(expression);
        if (value) return value;
      } catch (err) {
        lastError = err;
      }
      await sleep(250);
    }
    const body = await this.eval("document.body.innerText.replace(/\\s+/g, ' ').slice(0, 300)").catch(() => "?");
    throw new Error(`Timed out waiting for ${description}. Page: ${body}${lastError ? ` (${lastError.message})` : ""}`);
  }

  async invoke(command, payload) {
    const json = JSON.stringify(payload ?? {});
    return this.eval(`window.__TAURI__.invoke(${JSON.stringify(command)}, ${json})`);
  }

  async move(x, y) {
    await this.send("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
  }

  async upload(selector, filePath) {
    const document = await this.send("DOM.getDocument", { depth: 0 });
    const node = await this.send("DOM.querySelector", {
      nodeId: document.result.root.nodeId,
      selector,
    });
    if (!node.result?.nodeId) throw new Error(`Selector not found: ${selector}`);
    await this.send("DOM.setFileInputFiles", {
      nodeId: node.result.nodeId,
      files: [filePath],
    });
  }

  close() {
    if (this.ws) {
      try { this.ws.close(); } catch {}
      this.ws = null;
    }
  }
}

function launchPeer(label, exe, dataDir, wvDir, cdpPort, extraEnv = {}) {
  if (!fs.existsSync(exe)) throw new Error(`${label} executable not found: ${exe}`);
  const env = {
    ...process.env,
    REMOTE_CONTROL_DATA_DIR: dataDir,
    REMOTE_CONTROL_SIGNALING_URL: signalingUrl,
    WEBVIEW2_USER_DATA_FOLDER: wvDir,
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${cdpPort}`,
    ...extraEnv,
  };
  const child = spawn(exe, [], {
    cwd: path.dirname(exe),
    env,
    stdio: "ignore",
  });
  child.on("error", (err) => log(`${label} process error: ${err.message}`));
  log(`Launched ${label} (pid ${child.pid}, CDP ${cdpPort})`);
  return child;
}

async function waitForHostState(host, expected) {
  const state = await host.waitFor(
    `(async()=>((await window.__TAURI__.invoke('get_host_session_status')).state===${JSON.stringify(expected)}))()`,
    `host session state '${expected}'`,
  );
  assert(state === true, `host session state is ${expected}`);
}

async function clickViewerConnect(viewer, hostDisplayId) {
  await viewer.waitFor(
    `Array.from(document.querySelectorAll('button.shiny-cta')).some((b) => b.innerText.replace(/\\s+/g, ' ').trim() === 'Connect')`,
    "viewer host Connect button",
  );
  const clicked = await viewer.eval(`(() => {
    const hostId = ${JSON.stringify(hostDisplayId)};
    const buttons = Array.from(document.querySelectorAll('button.shiny-cta'))
      .filter((b) => b.innerText.replace(/\\s+/g, ' ').trim() === 'Connect');
    const target = buttons.find((button) => {
      let el = button;
      for (let i = 0; i < 6 && el; i++, el = el.parentElement) {
        if ((el.innerText || '').includes(hostId)) return true;
      }
      return false;
    });
    if (!target) return false;
    target.click();
    return true;
  })()`);
  assert(clicked === true, `viewer clicked Connect for host ${hostDisplayId}`);
}

// Element.click() also works on clipped buttons. Verify the user can actually
// reach each control with a mouse, including after scrolling the host panel.
async function checkHostButton(host, label, scroll = true) {
  await host.waitFor(`(() => {
    const button = Array.from(document.querySelectorAll('button'))
      .find(b => b.innerText.trim() === ${JSON.stringify(label)});
    if (!button || button.disabled) return false;
    if (${scroll}) button.scrollIntoView({ block: 'center' });
    const r = button.getBoundingClientRect();
    return button.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2));
  })()`, `reachable host button: ${label}`);
  assert(true, `host can click ${label}`);
}

async function waitForViewerSession(viewer) {
  await viewer.waitFor(
    `(async()=>((await window.__TAURI__.invoke('get_connection_state'))==='connected'))()`,
    "viewer connection state 'connected'",
  );
  await viewer.waitFor(
    `(() => {
      const c = document.querySelector('canvas');
      return !!c && c.width > 0 && c.height > 0 &&
        !document.querySelector('[data-video-pending]') &&
        !document.body.innerText.includes('Video pipeline diagnostic');
    })()`,
    "viewer canvas to paint a decoded frame",
  );
  assert(true, "viewer session connected and canvas painted a decoded frame");
}

async function setHostCheckbox(host, labelText, desired) {
  const result = await host.eval(`(() => {
    const labels = Array.from(document.querySelectorAll('label'));
    const label = labels.find((l) => l.innerText.replace(/\\s+/g, ' ').trim().startsWith(${JSON.stringify(labelText)}));
    if (!label) return 'label-not-found';
    const input = label.querySelector('input[type="checkbox"]');
    if (!input) return 'input-not-found';
    if (input.checked !== ${desired ? "true" : "false"}) input.click();
    return 'ok';
  })()`);
  if (result !== "ok") throw new Error(`Could not set host checkbox '${labelText}': ${result}`);
  await sleep(120);
  const checked = await host.eval(`(() => {
    const labels = Array.from(document.querySelectorAll('label'));
    const label = labels.find((l) => l.innerText.replace(/\\s+/g, ' ').trim().startsWith(${JSON.stringify(labelText)}));
    return !!label?.querySelector('input[type="checkbox"]')?.checked;
  })()`);
  assert(checked === desired, `host checkbox '${labelText}' is ${desired}`);
}

async function showViewerToolbar(viewer) {
  await viewer.move(600, 400);
  await viewer.waitFor(`!!document.querySelector('input[type="file"]')`, "viewer toolbar to be visible", 5000);
}

async function uploadViaUi(viewer, filePath) {
  await showViewerToolbar(viewer);
  await viewer.upload('input[type="file"]', filePath);
}

function sha256File(filePath) {
  return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function readLogTail(filePath, lines = 12) {
  try {
    return fs.readFileSync(filePath, "utf8").trim().split(/\r?\n/).slice(-lines).join("\n");
  } catch {
    return "(log unavailable)";
  }
}

async function run() {
  log(`Run directory: ${runDir}`);
  assert(hostCdpPort !== viewerCdpPort, "CDP ports are distinct");
  if (await tcpReachable("127.0.0.1", hostCdpPort)) throw new Error(`CDP port ${hostCdpPort} is already in use`);
  if (await tcpReachable("127.0.0.1", viewerCdpPort)) throw new Error(`CDP port ${viewerCdpPort} is already in use`);

  await ensureSignaling();

  hostProcess = launchPeer("host", hostExe, hostDataDir, hostWvDir, hostCdpPort, args["software-encoder"]
    ? { REMOTE_CONTROL_DISABLE_HARDWARE_ENCODER: "1" }
    : {});
  viewerProcess = launchPeer("viewer", viewerExe, viewerDataDir, viewerWvDir, viewerCdpPort);

  hostCdp = new CdpClient("host", hostCdpPort);
  viewerCdp = new CdpClient("viewer", viewerCdpPort);
  await Promise.all([hostCdp.connect(), viewerCdp.connect()]);
  await Promise.all([
    hostCdp.waitFor(`typeof window.__TAURI__?.invoke === 'function'`, "host Tauri bridge"),
    viewerCdp.waitFor(`typeof window.__TAURI__?.invoke === 'function'`, "viewer Tauri bridge"),
  ]);

  const hostId = await hostCdp.invoke("get_local_device_id");
  const viewerId = await viewerCdp.invoke("get_local_device_id");
  assert(/^[0-9A-F]{4}-[0-9A-F]{4}$/.test(hostId), `host Device ID is short format (${hostId})`);
  assert(/^[0-9A-F]{4}-[0-9A-F]{4}$/.test(viewerId), `viewer Device ID is short format (${viewerId})`);
  assert(hostId !== viewerId, "host and viewer have distinct Device IDs");

  // Leave the host on Connect. Incoming requests must surface automatically.
  assert((await hostCdp.invoke("get_auto_accept")) === false, "trusted auto-accept starts OFF for a fresh host profile");
  await hostCdp.invoke("toggle_auto_accept", { enabled: true });

  // Wait for discovery, then start a connection request.
  await viewerCdp.waitFor(
    `(async()=>{const d=await window.__TAURI__.invoke('get_devices'); return d.some(x=>x.display_id===${JSON.stringify(hostId)});})()`,
    "viewer to discover host",
  );
  assert(true, "viewer discovered host over signaling");
  await clickViewerConnect(viewerCdp, hostId);

  await waitForHostState(hostCdp, "awaiting_approval");
  await viewerCdp.waitFor(`document.body.innerText.includes("Waiting for the host to respond")`, "viewer waiting for approval");
  await checkHostButton(hostCdp, "Approve Access");
  await checkHostButton(hostCdp, "Reject");
  assert(await hostCdp.invoke("get_auto_accept"), "unknown viewer still requires approval with auto-accept ON");
  const pending = await hostCdp.invoke("get_host_session_status");
  assert(pending.client_verified === true, "host approval shows Verified badge state");
  assert(pending.client_device_id === viewerId, "host approval Device ID matches viewer");
  assert(!!pending.client_name, "host approval includes requester PC name");
  assert(!!pending.client_platform, "host approval includes requester platform");
  assert(!!pending.client_address, "host approval includes requester address");
  assert(typeof pending.client_public_key === "string" && pending.client_public_key.length === 64, "host approval includes full Ed25519 public key");
  await hostCdp.waitFor(
    `document.body.innerText.includes('Auto-accept also requires')`,
    "approval UI Remember/Auto-Accept explanation",
    8000,
  );
  assert(true, "approval UI explains that Remember also needs Trusted Auto-Accept ON");

  // Reject path.
  const rejected = await hostCdp.eval(`(() => {
    const b = Array.from(document.querySelectorAll('button'))
      .find((x) => x.innerText.replace(/\\s+/g, ' ').trim() === 'Reject');
    if (!b) return false;
    b.click();
    return true;
  })()`);
  assert(rejected === true, "host Reject button clicked");
  await viewerCdp.waitFor(
    `document.body.innerText.includes('Connection request was rejected by the host')`,
    "viewer rejection message",
  );
  assert(true, "viewer shows host rejection reason");
  const returned = await viewerCdp.eval(`(() => {
    const b = Array.from(document.querySelectorAll('button'))
      .find((x) => x.innerText.replace(/\\s+/g, ' ').trim() === 'Return to Dashboard');
    if (!b) return false;
    b.click();
    return true;
  })()`);
  assert(returned === true, "viewer returned to dashboard after rejection");
  await viewerCdp.waitFor(`!document.querySelector('canvas')`, "viewer dashboard after rejection");
  await waitForHostState(hostCdp, "idle");

  await hostCdp.eval(`Array.from(document.querySelectorAll('button'))
    .find(b => b.innerText.includes('Trusted Auto-Accept: ON')).click()`);
  await hostCdp.waitFor(`document.body.innerText.includes('Trusted Auto-Accept: OFF')`, "manual approval mode");

  // Second request: approve with Keyboard + Files disabled and Remember checked.
  await clickViewerConnect(viewerCdp, hostId);
  await waitForHostState(hostCdp, "awaiting_approval");
  await hostCdp.waitFor(
    `document.body.innerText.toLowerCase().includes('grant permissions')`,
    "second approval permissions UI",
    8000,
  );
  await setHostCheckbox(hostCdp, "Keyboard", false);
  await setHostCheckbox(hostCdp, "Files", false);
  await setHostCheckbox(hostCdp, "Remember this PC", true);
  const approved = await hostCdp.eval(`(() => {
    const b = Array.from(document.querySelectorAll('button'))
      .find((x) => x.innerText.replace(/\\s+/g, ' ').trim() === 'Approve Access');
    if (!b) return false;
    b.click();
    return true;
  })()`);
  assert(approved === true, "host Approve Access button clicked");
  await waitForHostState(hostCdp, "active");
  const activeRestricted = await hostCdp.invoke("get_host_session_status");
  assert(activeRestricted.permissions?.keyboard === false, "host enforces Keyboard permission OFF");
  assert(activeRestricted.permissions?.files === false, "host enforces Files permission OFF");
  assert(activeRestricted.permissions?.screen === true, "host keeps Screen permission ON");
  await waitForViewerSession(viewerCdp);

  const hostDownloads = path.join(path.dirname(hostExe), "downloads");
  fs.mkdirSync(hostDownloads, { recursive: true });
  const testDir = path.join(runDir, "uploads");
  fs.mkdirSync(testDir, { recursive: true });

  // Denied upload must produce an explicit error in the viewer and no file.
  const rejectName = `rc-validation-reject-${runId}.bin`;
  const rejectPath = path.join(testDir, rejectName);
  fs.writeFileSync(rejectPath, crypto.randomBytes(Math.max(1024, uploadSizeKb * 1024)));
  const rejectDest = path.join(hostDownloads, rejectName);
  fs.rmSync(rejectDest, { force: true });
  await uploadViaUi(viewerCdp, rejectPath);
  const rejectToast = await viewerCdp.waitFor(
    `document.querySelector('[role="status"]')?.innerText || ''`,
    "viewer file rejection notice",
  );
  assert(rejectToast.includes("File not sent") && rejectToast.includes("File transfers are not permitted"), "viewer shows host file rejection acknowledgment");
  await sleep(500);
  assert(!fs.existsSync(rejectDest), "denied upload did not create a host file");

  // Trusted device is remembered, auto-accept is still OFF -> warning visible.
  await hostCdp.waitFor(`document.body.innerText.includes('auto-accept is OFF')`, "trusted-auto-accept OFF warning");
  assert(true, "host UI warns that trusted devices still require approval while auto-accept is OFF");

  // Host-initiated termination; viewer must return to dashboard and host stay idle.
  await hostCdp.eval("document.querySelector('main').scrollTop = 10000");
  await checkHostButton(hostCdp, "Disconnect Session", false);
  const hostStop = await hostCdp.eval(`(() => {
    const b = Array.from(document.querySelectorAll('button'))
      .find((x) => x.innerText.replace(/\\s+/g, ' ').trim() === 'Disconnect Session');
    if (!b) return false;
    b.click();
    return true;
  })()`);
  assert(hostStop === true, "host Disconnect Session button clicked");
  await waitForHostState(hostCdp, "idle");
  await viewerCdp.waitFor(`!document.querySelector('canvas')`, "viewer dashboard after host termination", timeoutMs + 3000);
  assert(true, "viewer returned to dashboard after host termination");
  await sleep(3000);
  const afterTerminate = await hostCdp.invoke("get_host_session_status");
  assert(afterTerminate.state === "idle", "host stays idle after termination (no ghost auto-accept/reconnect)");

  // Turn Trusted Auto-Accept ON, verify UI state, and reconnect without approval.
  const autoClicked = await hostCdp.eval(`(() => {
    const b = Array.from(document.querySelectorAll('button'))
      .find((x) => x.innerText.includes('Trusted Auto-Accept'));
    if (!b) return false;
    if (b.innerText.includes(': OFF')) b.click();
    return true;
  })()`);
  assert(autoClicked === true, "host Trusted Auto-Accept toggle clicked");
  await hostCdp.waitFor(
    `(async()=>await window.__TAURI__.invoke('get_auto_accept'))()`,
    "trusted auto-accept to turn ON",
  );
  assert((await hostCdp.invoke("get_auto_accept")) === true, "trusted auto-accept backend state is ON");

  await clickViewerConnect(viewerCdp, hostId);
  await waitForHostState(hostCdp, "active");
  const autoAccepted = await hostCdp.invoke("get_host_session_status");
  assert(autoAccepted.permissions?.files === true, "auto-accepted trusted session restores default permissions");
  await waitForViewerSession(viewerCdp);
  assert(true, "remembered viewer auto-accepted without a new approval prompt");
  await checkHostButton(hostCdp, "Disconnect Session", false);

  // Successful upload: wait for host ack, then verify bytes/hash.
  const acceptName = `rc-validation-accept-${runId}.bin`;
  const acceptPath = path.join(testDir, acceptName);
  fs.writeFileSync(acceptPath, crypto.randomBytes(Math.max(4096, uploadSizeKb * 1024)));
  const acceptDest = path.join(hostDownloads, acceptName);
  fs.rmSync(acceptDest, { force: true });
  const sourceHash = sha256File(acceptPath);
  await uploadViaUi(viewerCdp, acceptPath);
  const acceptToast = await viewerCdp.waitFor(
    `document.querySelector('[role="status"]')?.innerText || ''`,
    "viewer file success notice",
  );
  assert(acceptToast.includes("Sent") && acceptToast.includes(acceptName), "viewer reports acknowledged file upload success");
  const deadline = Date.now() + timeoutMs;
  while (!fs.existsSync(acceptDest) && Date.now() < deadline) await sleep(150);
  assert(fs.existsSync(acceptDest), "host saved uploaded file");
  const destHash = sha256File(acceptDest);
  assert(destHash === sourceHash, "uploaded file SHA-256 matches source");
  createdUploads.push(acceptDest);

  // Live diagnostics.
  let diagnostics = null;
  const diagDeadline = Date.now() + timeoutMs;
  while (Date.now() < diagDeadline) {
    diagnostics = await viewerCdp.invoke("get_diagnostics");
    if (diagnostics && diagnostics.fps > 0 && diagnostics.resolution && diagnostics.resolution !== "—") break;
    await sleep(500);
  }
  assert(diagnostics && diagnostics.fps > 0, `viewer diagnostics report live FPS (${diagnostics?.fps})`);
  assert(diagnostics.codec && diagnostics.codec !== "—", `active codec reported (${diagnostics.codec})`);
  assert(diagnostics.resolution && diagnostics.resolution !== "—", `capture resolution reported (${diagnostics.resolution})`);

  // Viewer-initiated disconnect via UI toolbar.
  await showViewerToolbar(viewerCdp);
  const viewerDisconnect = await viewerCdp.eval(`(() => {
    const b = Array.from(document.querySelectorAll('button'))
      .find((x) => x.title === 'Disconnect Remote Session');
    if (!b) return false;
    b.click();
    return true;
  })()`);
  assert(viewerDisconnect === true, "viewer Disconnect button clicked");
  await waitForHostState(hostCdp, "idle");
  await viewerCdp.waitFor(`!document.querySelector('canvas')`, "viewer dashboard after disconnect");
  await sleep(1500);
  assert((await hostCdp.invoke("get_host_session_status")).state === "idle", "host remains idle after viewer disconnect");

  log(`Summary: ${passed.length} checks passed`);
  log(`Diagnostics: ${JSON.stringify(diagnostics)}`);
  success = true;
}

(async () => {
  let failure = null;
  try {
    await run();
  } catch (err) {
    failure = err;
    console.error(`\nFAILED: ${err?.stack || err}`);
  } finally {
    if (hostCdp) hostCdp.close();
    if (viewerCdp) viewerCdp.close();
    if (!keepRunning) {
      killTree(viewerProcess);
      killTree(hostProcess);
    }
    if (signalingProcess) killTree(signalingProcess);
    if (failure || !success) {
      console.error("\nHost log tail:\n" + readLogTail(path.join(hostDataDir, "remote-control.log")));
      console.error("\nViewer log tail:\n" + readLogTail(path.join(viewerDataDir, "remote-control.log")));
      console.error(`\nArtifacts kept at: ${runDir}`);
    } else {
      if (!keepData && !keepRunning) {
        for (const uploaded of createdUploads) fs.rmSync(uploaded, { force: true });
        // WebView2/process teardown can hold profile files for a moment.
        let removed = false;
        for (let attempt = 0; attempt < 20 && !removed; attempt++) {
          try {
            fs.rmSync(runDir, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
            removed = true;
          } catch (err) {
            if (attempt === 19) {
              log(`Cleanup warning: could not remove ${runDir}: ${err.message}`);
            } else {
              await sleep(250);
            }
          }
        }
        if (removed) log("Cleaned up temporary validation data");
      } else {
        log(`Artifacts kept at: ${runDir}`);
        if (createdUploads.length) log(`Downloaded test file kept at: ${createdUploads.join(", ")}`);
        if (keepRunning) log("Peer processes left running (--keep-running)");
      }
    }
    process.exit(failure ? 1 : 0);
  }
})();
