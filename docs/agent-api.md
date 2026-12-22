# VNT Agent API

VNT Remote exposes a local, machine-readable control plane for automation and
AI agents. It is independent of the media WebSocket and does not require AX/UI
automation to discover devices, inspect sessions, or open a remote window.

## Endpoint and authentication

When the desktop application starts, it creates an `agent` directory under its
application data directory:

- macOS: `~/Library/Application Support/com.vnt.remote/agent/`
- Windows: `%APPDATA%\com.vnt.remote\agent\`
- Linux: `$XDG_DATA_HOME/com.vnt.remote/agent/` (or `~/.local/share/...`)

On Unix the app sets the Agent directory to `0700`, its files and socket to
`0600`, and stores the endpoint, protocol version, and relative `tokenFile` in
`agent.json`. On Windows the fallback endpoint is a random loopback TCP port;
the bearer token is read from the app-data directory and relies on that
directory's inherited Windows ACL. The bearer token is never returned by the
API or written to application logs.

The wire format is one JSON request and one JSON response per line:

```json
{ "jsonrpc": "2.0", "id": 1, "method": "profiles.list", "params": {}, "token": "..." }
```

Every response contains `schemaVersion`, `timestampUs`, `ok`, and either
`data` or a stable `{ "code", "message" }` error. Agents should branch on the
error `code`, not on localized text. Requests are limited to 64 KiB.

For a shell-friendly client:

```sh
npm run agent -- capabilities
npm run agent -- profiles.list
npm run agent -- devices.list
npm run agent -- sessions.list
printf '%s' '{"sessionId":"remote-1"}' | npm run agent -- session.health -
```

Pass non-secret parameter JSON through standard input and use `-` as the
parameter argument. This keeps parameters out of the client's argument vector,
but shell text and tool history may still record input. Do not use it for
passwords or lease tokens, or include either in command arguments, logs, or
saved examples.

Set `VNT_AGENT_DIR` only when the running app's Agent directory is in a custom
location; this overrides client-side discovery.

## Codex Skill

The discoverable Codex skill source is
`.agents/skills/vnt-remote-control/SKILL.md`. Install or refresh it for the
current user with:

```sh
skill_dir="${CODEX_HOME:-$HOME/.codex}/skills/vnt-remote-control"
mkdir -p "$skill_dir"
cp -R .agents/skills/vnt-remote-control/. "$skill_dir/"
```

Invoke it as `$vnt-remote-control`. The bundled client is dependency-free and
uses the running app's local authenticated endpoint.

## Methods

### Read-only methods

- `capabilities` returns the schema version, available methods, and whether
  agent input is enabled. Input is disabled by default; a caller must request
  and hold a short-lived control lease before sending any input.
- `profiles.list` returns configured VNT profiles and their connection phase,
  errors, and online devices.
- `devices.list` flattens online devices with profile ID, node ID, connection
  ID, `networkCode`, and the current direct-path flag.
- `server.status` returns the local host status and active host sessions.
- `sessions.list` returns every GUI session label, state, negotiated session
  information, and the latest diagnostics snapshot.
- `session.health` accepts `{ "sessionId": "remote-1" }` and returns the same
  structured snapshot for one session.
- `session.frame` returns one explicit PNG preview of a decoded remote frame;
  health polling never captures frames implicitly.

For a visual check, request one bounded preview:

```sh
printf '%s' '{"sessionId":"remote-1","maxWidth":1280,"maxHeight":720}' |
  npm run agent -- session.frame -
```

The default output is bounded to 1280×720, with hard limits of 1920×1080, one
capture per session per second, and 8 MiB per PNG. The response includes stream
generation, epoch, sequence, and frame age. Direct JSONL callers receive the
PNG as `imageBase64`; the bundled CLI writes it to a private temporary file and
returns `framePath` instead of printing the image bytes. A new capture replaces
the previous preview for that session. This reads back a frame through the
renderer GPU, so use it for occasional inspection rather than frame polling.
Remote frames may contain private desktop content.

### Session lifecycle

`session.open` accepts the same `ConnectParams` object as the desktop UI. The
request can also put that object under `params`. If fields are omitted, the
agent-safe defaults are H.264, 60 fps, 30 Mbps, no clipboard, no audio, and
`resolutionMode: "none"`. VNT sessions must include both `serverConfigId` and
`serverNodeId`; arbitrary VNT peers are rejected. The response returns a stable
local `sessionId` immediately with state `connecting`; poll `session.health`
until it becomes `connected` or reports a deterministic error.

Agent sessions force clipboard and audio off even if those fields are supplied
in the request; those channels require separate capabilities that are not part
of schema version 1.

`session.close` accepts the session ID and is idempotent. `session.open` and
`session.close` accept an optional `idempotencyKey`; a repeated key returns the
first successful result instead of repeating the operation.

If a visible desktop session already exists, use `session.requestControl` rather
than opening another session. It reuses the connected viewer and only issues a
short-lived input lease; it never creates a second media window:

```sh
printf '%s' '{"sessionId":"remote-1","confirm":true}' | npm run agent -- session.requestControl -
```

The request requires `confirm:true`, a connected non-view-only session, and an
available control channel. It returns `reused:true` and a lease with the same
shape as `session.open`. Only one active Agent lease is allowed per session;
another request returns `CONTROL_LEASE_ACTIVE` without revealing the existing
token. `session.requestControl` also accepts `leaseTtlMs` (1–300 seconds) and
`idempotencyKey`.

The lease serializes Agent callers only. A person can still send input from the
visible GPUI viewer while an Agent lease is active, so coordinate with the
operator before issuing automation events; the API does not silently seize the
UI input owner.

Only when the user explicitly requests remote input, open the session with
`control: true` and `confirm: true`, then send structured events. The bundled
client stores the short-lived lease in the private Agent directory and redacts
the token from its output; input and renewal calls use the matching
`sessionId`. Do not pass the lease in shell text:

```sh
printf '%s' '{"sessionId":"remote-1","events":[{"type":"mouseMove","x":0.5,"y":0.5}]}' | npm run agent -- session.input -
printf '%s' '{"sessionId":"remote-1"}' | npm run agent -- session.emergencyStop -
```

Direct JSONL clients must protect lease tokens themselves. Remote passwords are
not accepted by the Codex Skill's shell workflow; use the VNT UI for
authentication rather than placing a password in command or tool text.

Input is bounded to 64 events per request, normalized mouse coordinates, and
limited relative/wheel deltas. `session.emergencyStop` releases the active
lease and sends the existing protocol reset-input message. Closing a session
also revokes its lease. `session.renewLease` extends an unexpired lease.
Input and emergency-stop requests should include an `idempotencyKey` when the
caller may retry after a transport failure; a repeated key is accepted only
once.

## Health data

The diagnostics snapshot combines the existing protocol telemetry and native
renderer measurements: negotiated stream, server FPS/bitrate, target and
applied rate, transport budget and age, loss, RTT, traffic, FEC, decoder,
decode/submit latency, queue depth, and input timing. Unknown values remain
absent/null rather than being inferred from human-readable logs. A static
desktop may legitimately report zero new frames and low bitrate; agents must
use the stream freshness and desktop state together rather than treating low
bitrate alone as failure. `health.status` is `healthy` only after the current
renderer generation has presented at least one frame. If frames have decoded
but none were presented, the API reports `degraded` with
`PRESENTATION_NOT_OBSERVED`; if there is not enough frame evidence, it reports
`unknown`. `windowVisible` distinguishes a hidden/minimized viewer from a
visible window whose renderer is not presenting. A previously presented static
frame can remain healthy even when `videoFresh` is false, because lack of new
frames is not by itself evidence of blur or stutter.

Every received `screenStats` report carries `clientReceivedAtUs`, a monotonic
timestamp in the same clock domain as the JSON-RPC response's `timestampUs`.
Subtract it from the response timestamp before treating `serverFps`, bitrate,
or encoder fields as current; a static desktop may leave the last report cached.
`lossPermille` is the complete-video-frame delivery loss ratio in per-mille
units, not raw UDP packet loss or renderer-dropped frames (`666` means 66.6%).
Compare `feedbackReceivedFrames` and `feedbackLostFrames` before interpreting
the ratio; low sample counts can make it noisy. `feedbackIntervalMs` gives the
window duration and `feedbackAgeMs` gives the sample age when the host emitted
the statistic. These fields are optional when the host has no fresh feedback or
is running an older version. `rttMs` is the control-channel Ping/Pong RTT and
can be reused for up to four seconds; it is not a UDP media-path RTT.
`transportBudgetKbps` is a payload ceiling estimate, not a minimum or a
measured-throughput guarantee. `health.status` only turns a high-loss ratio
into `LOSS_HIGH` when the sample contains at least ten frames; with a smaller
sample, `checks.loss` is `null` until more evidence arrives. Legacy hosts that
do not include sample counts keep the existing threshold behavior.

`EncoderStatus.gpuTransform`, `inputQueueDepth`, and `inputDrops` are optional
because older hosts and encoders may not report them. `gpuTransform` describes
whether the encoder instance can use the GPU input/transform path; it does not
prove that the current frame used that path. `inputQueueDepth` is the host-side
queue of frames waiting for encoder input, not the driver's internal queue.
`inputDrops` is cumulative for the current encoder instance and resets when the
instance is replaced.

The API is local-only and read-only by default. Clipboard, file transfer, SAS,
and arbitrary host injection remain unavailable to the Agent API.
