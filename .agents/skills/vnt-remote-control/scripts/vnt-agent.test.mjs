import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

const client = fileURLToPath(new URL('./vnt-agent.mjs', import.meta.url));

async function fakeAgent(handler, run) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vnt-agent-test-'));
  const agentDir = path.join(root, 'agent');
  fs.mkdirSync(agentDir, { mode: 0o700 });
  fs.writeFileSync(path.join(agentDir, 'token'), 'test-token');
  const requests = [];
  const server = net.createServer((socket) => {
    let buffer = '';
    socket.setEncoding('utf8');
    socket.on('data', (chunk) => {
      buffer += chunk;
      const newline = buffer.indexOf('\n');
      if (newline < 0) return;
      const request = JSON.parse(buffer.slice(0, newline));
      requests.push(request);
      socket.end(
        `${JSON.stringify({
          jsonrpc: '2.0',
          id: request.id,
          schemaVersion: 1,
          timestampUs: 1,
          ...handler(request),
        })}\n`,
      );
    });
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  const endpoint = `tcp://127.0.0.1:${server.address().port}`;
  fs.writeFileSync(
    path.join(agentDir, 'agent.json'),
    JSON.stringify({ schemaVersion: 1, endpoint, tokenFile: 'token' }),
  );
  try {
    await run({ agentDir, root, requests });
  } finally {
    await new Promise((resolve) => server.close(resolve));
    fs.rmSync(root, { recursive: true, force: true });
  }
}

function invoke(method, params, agentDir, tempDir) {
  return new Promise((resolve, reject) => {
    const child = spawn(
      process.execPath,
      [client, method, params === null ? '{}' : JSON.stringify(params)],
      {
        env: {
          ...process.env,
          VNT_AGENT_DIR: agentDir,
          TMPDIR: tempDir,
          TMP: tempDir,
          TEMP: tempDir,
        },
        stdio: ['ignore', 'pipe', 'pipe'],
      },
    );
    let stdout = '';
    let stderr = '';
    child.stdout.setEncoding('utf8');
    child.stderr.setEncoding('utf8');
    child.stdout.on('data', (chunk) => (stdout += chunk));
    child.stderr.on('data', (chunk) => (stderr += chunk));
    child.once('error', reject);
    child.once('close', (code) => {
      try {
        resolve({ code, response: JSON.parse(stdout), stderr });
      } catch (error) {
        reject(new Error(`CLI output was not JSON: ${stderr}${stdout}`, { cause: error }));
      }
    });
  });
}

test('session.open stores a 60-second lease and session.input injects it privately', async () => {
  await fakeAgent(
    (request) => {
      if (request.method === 'session.open') {
        return {
          ok: true,
          data: {
            sessionId: 'remote-test',
            controlLease: { token: 'do-not-print', expiresInMs: 60000 },
          },
        };
      }
      assert.equal(request.method, 'session.input');
      assert.equal(request.params.controlLease, 'do-not-print');
      return { ok: true, data: { sessionId: 'remote-test', accepted: true } };
    },
    async ({ agentDir, root, requests }) => {
      const opened = await invoke('session.open', { control: true, confirm: true }, agentDir, root);
      assert.equal(opened.code, 0);
      assert.equal(opened.response.data.controlLeaseAvailable, true);
      assert.equal(JSON.stringify(opened.response).includes('do-not-print'), false);
      const leasePath = path.join(
        agentDir,
        'leases',
        `${createHash('sha256').update('remote-test').digest('hex')}.json`,
      );
      const lease = JSON.parse(fs.readFileSync(leasePath, 'utf8'));
      assert.ok(lease.expiresAt - Date.now() > 50000);
      assert.ok(lease.expiresAt - Date.now() <= 60000);
      const input = await invoke(
        'session.input',
        { sessionId: 'remote-test', events: [{ type: 'wheel', dx: 0, dy: 1 }] },
        agentDir,
        root,
      );
      assert.equal(input.code, 0);
      assert.equal(input.response.data.accepted, true);
      assert.equal(JSON.stringify(input.response).includes('do-not-print'), false);
      assert.equal(requests.length, 2);
    },
  );
});

test('session.requestControl stores a lease and redacts it from reused-session output', async () => {
  await fakeAgent(
    (request) => {
      if (request.method === 'session.requestControl') {
        assert.equal(request.params.confirm, true);
        return {
          ok: true,
          data: {
            sessionId: 'remote-existing',
            state: 'connected',
            reused: true,
            controlLease: { token: 'reused-secret', expiresInMs: 30000 },
          },
        };
      }
      assert.equal(request.method, 'session.input');
      assert.equal(request.params.controlLease, 'reused-secret');
      return { ok: true, data: { sessionId: 'remote-existing', accepted: true } };
    },
    async ({ agentDir, root }) => {
      const requested = await invoke(
        'session.requestControl',
        { sessionId: 'remote-existing', confirm: true },
        agentDir,
        root,
      );
      assert.equal(requested.code, 0);
      assert.equal(requested.response.data.reused, true);
      assert.equal(requested.response.data.controlLeaseAvailable, true);
      assert.equal(JSON.stringify(requested.response).includes('reused-secret'), false);
      const input = await invoke(
        'session.input',
        { sessionId: 'remote-existing', events: [{ type: 'wheel', dx: 0, dy: 1 }] },
        agentDir,
        root,
      );
      assert.equal(input.code, 0);
      assert.equal(input.response.data.accepted, true);
    },
  );
});

test('session.frame writes a private PNG and omits its bytes from CLI output', async () => {
  const png = Buffer.concat([Buffer.from('89504e470d0a1a0a', 'hex'), Buffer.from([1, 2, 3])]);
  const sessionId = 'remote-frame-test';
  await fakeAgent(
    (request) => {
      assert.equal(request.method, 'session.frame');
      return {
        ok: true,
        data: {
          sessionId,
          mimeType: 'image/png',
          imageBase64: png.toString('base64'),
          width: 1,
          height: 1,
        },
      };
    },
    async ({ agentDir, root }) => {
      const result = await invoke('session.frame', { sessionId }, agentDir, root);
      assert.equal(result.code, 0);
      assert.equal(result.response.data.bytes, png.length);
      assert.equal(result.response.data.imageBase64, undefined);
      assert.equal(fs.readFileSync(result.response.data.framePath).equals(png), true);
      if (process.platform !== 'win32') {
        assert.equal(fs.statSync(result.response.data.framePath).mode & 0o777, 0o600);
        assert.equal(fs.statSync(path.dirname(result.response.data.framePath)).mode & 0o777, 0o700);
      }
    },
  );
});
