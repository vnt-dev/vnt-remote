---
name: vnt-remote-control
description: Discover and inspect VNT Remote devices and sessions, troubleshoot live connection quality, and control a remote desktop only when the user explicitly asks.
metadata:
  short-description: Inspect and operate VNT Remote sessions
---

# VNT Remote Control

Use the local VNT Agent API instead of automating the VNT window when the task is to discover a VNT peer, inspect a session, connect, diagnose stream quality, or perform explicitly requested remote input.

## Start safely

Use the bundled dependency-free Node client:

```sh
node "${CODEX_HOME:-$HOME/.codex}/skills/vnt-remote-control/scripts/vnt-agent.mjs" capabilities
node "${CODEX_HOME:-$HOME/.codex}/skills/vnt-remote-control/scripts/vnt-agent.mjs" profiles.list
node "${CODEX_HOME:-$HOME/.codex}/skills/vnt-remote-control/scripts/vnt-agent.mjs" devices.list
```

The VNT desktop app must already be running a build that exposes the Agent API. If the client reports that the API is unavailable, do not launch a second VNT identity or build/install a package as a workaround; report that the currently running app needs an API-enabled local build. `session.open` creates a visible remote-viewer window; this API is not a headless video renderer.

Resolve a requested target from `devices.list` and match its exact `id` or `connectionId` together with `profileId`. If the target is absent or ambiguous, report that instead of choosing a similarly named device. For VNT sessions, use the selected device entry's `id` as `serverNodeId`, its `connectionId` as `host`, that same entry's `networkCode` as `serverNetworkCode`, its `profileId` as `serverConfigId`, and port `29875`. Do not substitute an unrelated public address.

## Session workflow

Open view-only unless the user explicitly requests keyboard or mouse control. If
`sessions.list` already shows the requested connected viewer, call
`session.requestControl` with `confirm:true` instead of opening another session;
it reuses the existing media window and only issues an input lease. Keep
optional clipboard and audio disabled. The client accepts non-secret JSON
parameters on standard input with `-` as the params argument. This avoids
putting them in the client's argument vector, but shell command text and tool
history can still retain input; do not use this pattern for passwords or lease
tokens.

```sh
printf '%s' '{"transport":"vnt","serverConfigId":"<profileId>","serverNodeId":"<device.id>","serverNetworkCode":"<networkCode>","host":"<connectionId>","port":29875,"password":"","clipboardEnabled":false,"audioEnabled":false}' |
  node "${CODEX_HOME:-$HOME/.codex}/skills/vnt-remote-control/scripts/vnt-agent.mjs" session.open -
```

For an existing connected session:

```sh
printf '%s' '{"sessionId":"remote-1","confirm":true}' |
  node "${CODEX_HOME:-$HOME/.codex}/skills/vnt-remote-control/scripts/vnt-agent.mjs" session.requestControl -
```

Save the returned `sessionId`, then poll `session.health` for a terminal connection state. Use the stable error `code`, not localized error text, to decide whether to retry or report a failure. Do not repeatedly retry authentication, offline-target, or permission errors. Close only sessions opened for this task:

```sh
printf '%s' '{"sessionId":"<sessionId>"}' |
  node "${CODEX_HOME:-$HOME/.codex}/skills/vnt-remote-control/scripts/vnt-agent.mjs" session.health -
printf '%s' '{"sessionId":"<sessionId>"}' |
  node "${CODEX_HOME:-$HOME/.codex}/skills/vnt-remote-control/scripts/vnt-agent.mjs" session.close -
```

When visual confirmation is explicitly needed, capture one bounded frame:

```sh
printf '%s' '{"sessionId":"<sessionId>","maxWidth":1280,"maxHeight":720}' |
  node "${CODEX_HOME:-$HOME/.codex}/skills/vnt-remote-control/scripts/vnt-agent.mjs" session.frame -
```

The CLI writes the PNG to a private temporary file and returns its `framePath`; use that path with an image viewer. A session allows one capture per second, the default is 1280×720, the hard limit is 1920×1080, and each PNG is capped at 8 MiB. Capturing performs one GPU readback, so use occasional previews rather than polling frames. The image can contain private remote-screen content and the next preview replaces it.

If remote authentication requires a password, do not pass it through a shell command or this CLI. Ask the user to authenticate through the VNT UI or another approved secure interaction. Never put a password in command arguments, shell text, skill text, logs, or a saved example. Do not guess or retry passwords.

## Explicit input control

Do not request a control lease merely to view or diagnose a session. Only request one when the user explicitly asks for a remote action. Open that session with `control: true` and `confirm: true`. The bundled client stores the short-lived lease in the private Agent directory and redacts its token from output; `session.input` and `session.renewLease` load it by `sessionId`, so do not pass a lease token in a command. Send only the minimum requested events, then call `session.emergencyStop` to release input before closing the session. If a lease expires, the server resets held input; do not silently reopen control.

The API accepts at most 64 events per input request and validates normalized mouse coordinates and bounded deltas. Supported event shapes are `mouseMove`, `mouseRelative`, `mouseButton`, `wheel`, `key`, `reset`, and `heartbeat`. Never use the remote desktop for actions outside the user's request. Clipboard, file transfer, audio and SAS are not available through this Agent API.

## Quality diagnosis

Use `session.health` and its structured diagnostics. Do not treat the configured bitrate as a guaranteed floor: it is a ceiling, and low bitrate can be normal on a static desktop. To diagnose blur or stutter, inspect a period with visible motion and compare submitted-frame freshness, decode/submit latency, queue depth, loss, RTT and bitrate-budget age. Use `session.frame` only when visual confirmation is necessary. A direct P2P path alone does not prove the media stream is healthy. Do not optimize for a fixed 60 Hz target; judge whether the stream stays clear and interaction feels fluid.

Before interpreting server FPS, bitrate, or encoder status, compare `network.clientReceivedAtUs` with the JSON-RPC response `timestampUs`; static desktops may leave the last host `screenStats` report cached. `network.lossPermille` is complete video-frame delivery loss, not raw UDP packet loss or renderer drops; compare `feedbackReceivedFrames` and `feedbackLostFrames` and check `feedbackIntervalMs` and `feedbackAgeMs` before judging the ratio. Small samples are noisy; health reporting does not flag high loss until at least 10 frames are in the sample, and `checks.loss` is null below that threshold. `encoder.gpuTransform` reports GPU-path capability, not proof that the current frame used that path. `inputQueueDepth` is the host-side queue waiting for encoder input, and `inputDrops` is cumulative for the current encoder instance, resetting when it is replaced.

An Agent lease serializes Agent callers but does not block a person using the
visible GPUI viewer. Coordinate with the operator before sending automation
events; do not assume the lease owns all keyboard and mouse input.

Never expose the API bearer token, a control lease, passwords, or raw clipboard contents in user-facing output. Prefer stable IDs and summarized diagnostics; omit credentials and unrelated device details.
