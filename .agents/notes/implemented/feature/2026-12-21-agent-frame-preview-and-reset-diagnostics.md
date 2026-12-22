# Agent Note: 受限帧预览与流重置诊断

Status: implemented

## Problem

Live Agent testing could send scroll input but could not inspect the remote pixels, so accepted input and healthy connection state were too weak to confirm visible motion or blur. The same run observed frequent stream-generation changes, while a 60-second control lease disappeared before a roughly 15-second input sequence ended.

## Decision

Add an explicit read-only `session.frame` method rather than attaching image data to `session.health` or `sessions.list`. It renders one decoded `WindowFrame` through the renderer's existing GPU readback path, uses the same GPU that owns the decoder textures, caps output at 1920×1080 and 8 MiB PNG, defaults to 1280×720, and allows one preview per session per second. Readback and PNG encoding run off the async runtime. The bundled CLI writes the returned PNG to a private temporary file, reports the path and metadata, and omits the base64 payload from terminal output.

Lease creation, renewal, missing/expired validation, emergency stop, close, and watchdog expiry now have reason-coded logs without logging lease tokens. A pure lease-validation test verifies that a 60-second lease remains valid after 15 seconds. Host stream-reset announcements now log a stable cause, epoch, desktop generation, dimensions, and FPS; adaptive encoder rebuilds include old/applied and new target rates. Native encoder rate changes that require a replacement log the requested rate transition.

## Alternatives considered

- Putting frame bytes in health snapshots would increase every poll, expose screen content implicitly, and add GPU readback cost to routine diagnostics.
- Returning unbounded RGBA arrays would create large, unreadable JSON responses; the PNG path has explicit dimensions and byte limits.
- Treating every missing lease as ordinary expiry would hide the observed distinction between an absent server-side lease and a lease that is still present but past its deadline.
- Inferring the exact QSV reset cause from Mac-side generation counters is not supported; the host now records the trigger so the next Windows-side run can separate adaptive rebuilds, encoder self-restarts, and capture/size reconfiguration.

## Testing

`cargo test -p vnt-remote --lib agent_api::tests:: -- --test-threads=1` passed (10 tests), including PNG round-trip, frame-bound validation, and 60-second lease validity at 15 seconds. `cargo check -p vnt-remote -p vnt-host -p vnt-codec`, `cargo fmt --all -- --check`, and `git diff --check` passed. `npm run test:agent` passed (2 tests) for private frame-file output and 60-second lease persistence/injection without token disclosure. No installer, updater, remote session, or running application was replaced by these source changes.

## Consequences

Agents can explicitly retrieve a bounded remote-frame preview and correlate it with generation/epoch metadata; routine health polling remains image-free. Windows host logs can identify which reset path fired, but the active remote test has not yet run these new logs: the Windows host must run a build containing the change, and the local macOS Agent must be restarted with the new API before live verification. The previous 60-second lease disappearance remains unexplained until those reason logs are collected.
