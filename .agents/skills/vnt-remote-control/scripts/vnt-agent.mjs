#!/usr/bin/env node
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import net from 'node:net';
import { createHash } from 'node:crypto';
function dataDir() {
  if (process.env.VNT_AGENT_DIR) return process.env.VNT_AGENT_DIR;
  if (process.platform === 'darwin') {
    return path.join(os.homedir(), 'Library', 'Application Support', 'com.vnt.remote', 'agent');
  }
  if (process.platform === 'win32') {
    return path.join(
      process.env.APPDATA ?? path.join(os.homedir(), 'AppData', 'Roaming'),
      'com.vnt.remote',
      'agent',
    );
  }
  return path.join(
    process.env.XDG_DATA_HOME ?? path.join(os.homedir(), '.local', 'share'),
    'com.vnt.remote',
    'agent',
  );
}
function loadEndpoint() {
  const directory = dataDir();
  const manifest = JSON.parse(fs.readFileSync(path.join(directory, 'agent.json'), 'utf8'));
  const token = fs.readFileSync(path.join(directory, manifest.tokenFile ?? 'token'), 'utf8').trim();
  if (manifest.schemaVersion !== 1 || !token) throw new Error('invalid VNT Agent manifest');
  return { directory, manifest, token };
}
function connect(endpoint, directory, onConnect) {
  if (endpoint.startsWith('unix://')) {
    return net.createConnection(path.join(directory, endpoint.slice('unix://'.length)), onConnect);
  }
  const address = new URL(endpoint);
  return net.createConnection({ host: address.hostname, port: Number(address.port) }, onConnect);
}
function leasePath(directory, sessionId) {
  const leaseDirectory = path.join(directory, 'leases');
  fs.mkdirSync(leaseDirectory, { recursive: true, mode: 0o700 });
  if (process.platform !== 'win32') fs.chmodSync(leaseDirectory, 0o700);
  const key = createHash('sha256').update(sessionId).digest('hex');
  return path.join(leaseDirectory, `${key}.json`);
}
function saveLease(directory, sessionId, controlLease, expiresInMs = controlLease.expiresInMs) {
  if (
    typeof sessionId !== 'string' ||
    typeof controlLease?.token !== 'string' ||
    !Number.isFinite(expiresInMs) ||
    expiresInMs <= 0
  ) {
    return false;
  }
  const file = leasePath(directory, sessionId);
  fs.writeFileSync(
    file,
    JSON.stringify({ sessionId, token: controlLease.token, expiresAt: Date.now() + expiresInMs }),
    { mode: 0o600 },
  );
  if (process.platform !== 'win32') fs.chmodSync(file, 0o600);
  return true;
}
function loadLease(directory, sessionId) {
  if (typeof sessionId !== 'string') return undefined;
  const file = leasePath(directory, sessionId);
  try {
    const lease = JSON.parse(fs.readFileSync(file, 'utf8'));
    if (lease.sessionId !== sessionId || typeof lease.token !== 'string') return undefined;
    if (!Number.isFinite(lease.expiresAt) || lease.expiresAt <= Date.now()) {
      fs.rmSync(file, { force: true });
      return undefined;
    }
    return lease;
  } catch {
    return undefined;
  }
}
function removeLease(directory, sessionId) {
  if (typeof sessionId !== 'string') return;
  fs.rmSync(leasePath(directory, sessionId), { force: true });
}
function saveFrame(data, sessionId) {
  if (
    data?.mimeType !== 'image/png' ||
    typeof data.imageBase64 !== 'string' ||
    typeof sessionId !== 'string'
  ) {
    throw new Error('invalid frame preview');
  }
  const image = Buffer.from(data.imageBase64, 'base64');
  if (
    image.length > 8 * 1024 * 1024 ||
    image.subarray(0, 8).toString('hex') !== '89504e470d0a1a0a'
  ) {
    throw new Error('invalid or oversized PNG frame');
  }
  const directory = path.join(os.tmpdir(), 'vnt-agent-frames');
  fs.mkdirSync(directory, { recursive: true, mode: 0o700 });
  if (process.platform !== 'win32') fs.chmodSync(directory, 0o700);
  const key = createHash('sha256').update(sessionId).digest('hex');
  const file = path.join(directory, `${key}.png`);
  fs.writeFileSync(file, image, { mode: 0o600 });
  if (process.platform !== 'win32') fs.chmodSync(file, 0o600);
  delete data.imageBase64;
  data.framePath = file;
  data.bytes = image.length;
}
const [method = 'capabilities', rawParams = '{}'] = process.argv.slice(2);
let params;
try {
  params = JSON.parse(rawParams === '-' ? fs.readFileSync(0, 'utf8') : rawParams);
} catch (error) {
  console.error(`params must be JSON: ${error.message}`);
  process.exit(2);
}
let endpoint;
try {
  endpoint = loadEndpoint();
} catch (error) {
  console.error(`VNT Agent is not running: ${error.message}`);
  process.exit(1);
}
const sessionId = params && typeof params === 'object' ? params.sessionId : undefined;
if (
  ['session.input', 'session.renewLease'].includes(method) &&
  typeof sessionId === 'string' &&
  typeof params.controlLease !== 'string'
) {
  const lease = loadLease(endpoint.directory, sessionId);
  if (lease) params.controlLease = lease.token;
}

const socket = connect(endpoint.manifest.endpoint, endpoint.directory, () => {
  socket.write(
    `${JSON.stringify({ jsonrpc: '2.0', id: 1, method, params, token: endpoint.token })}\n`,
  );
});
let buffer = '';
socket.setEncoding('utf8');
socket.on('data', (chunk) => {
  buffer += chunk;
  const newline = buffer.indexOf('\n');
  if (newline < 0) return;
  const line = buffer.slice(0, newline);
  try {
    const response = JSON.parse(line);
    if (
      response.ok &&
      ['session.open', 'session.requestControl'].includes(method) &&
      response.data?.controlLease
    ) {
      const controlLease = response.data.controlLease;
      try {
        if (!saveLease(endpoint.directory, response.data.sessionId, controlLease)) {
          throw new Error('invalid control lease');
        }
        response.data.controlLease = { expiresInMs: controlLease.expiresInMs };
        response.data.controlLeaseAvailable = true;
      } catch {
        delete response.data.controlLease;
        response.data.controlLeaseAvailable = false;
        process.stderr.write('VNT Agent could not store the short-lived control lease.\n');
      }
    }
    if (method === 'session.renewLease' && response.ok) {
      const previousLease = loadLease(endpoint.directory, sessionId);
      if (previousLease) {
        const saved = saveLease(endpoint.directory, sessionId, {
          token: previousLease.token,
          expiresInMs: response.data?.expiresInMs,
        });
        if (!saved) removeLease(endpoint.directory, sessionId);
      }
    }
    if (method === 'session.frame' && response.ok) {
      try {
        saveFrame(response.data, sessionId);
      } catch (error) {
        delete response.data?.imageBase64;
        response.ok = false;
        response.data = undefined;
        response.error = { code: 'FRAME_SAVE_FAILED', message: error.message };
      }
    }
    if (['session.close', 'session.emergencyStop'].includes(method) && response.ok) {
      removeLease(endpoint.directory, sessionId);
    }
    if (
      !response.ok &&
      ['CONTROL_LEASE_REQUIRED', 'CONTROL_LEASE_EXPIRED', 'CONTROL_LEASE_INVALID'].includes(
        response.error?.code,
      )
    ) {
      removeLease(endpoint.directory, sessionId);
    }
    process.stdout.write(`${JSON.stringify(response, null, 2)}\n`);
    process.exitCode = response.ok ? 0 : 1;
  } catch (error) {
    console.error(`invalid agent response: ${error.message}`);
    process.exitCode = 1;
  }
  socket.end();
});
socket.on('error', (error) => {
  console.error(`VNT Agent connection failed: ${error.message}`);
  process.exitCode = 1;
});
