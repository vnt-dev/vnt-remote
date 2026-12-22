# Agent Note: Agent 健康状态要求真实显示证据

Status: implemented

## Problem

Live Agent API polling showed a connected, decoded stream with 258 frames but zero displayed frames and no `lastSubmittedAtUs`. The health summary still returned `healthy` because it treated the existence of any diagnostics snapshot as proof that media was healthy. That could lead an Agent to accept an invisible or non-presenting viewer as a successful remote session.

## Decision

The current renderer generation must have presented at least one frame before end-to-end health can be reported as `healthy`. If decoding has occurred but no frame has been presented, the API reports `degraded` with `PRESENTATION_NOT_OBSERVED` and a false `presentation` check. It also reports whether the native viewer window is actually visible; a hidden or minimized viewer gets `VIEWER_WINDOW_HIDDEN`. Newly created remote viewer windows call GPUI's `Window::activate_window` so Agent-opened sessions can receive a visible first paint. If there is no decoded or presented frame evidence, status remains `unknown`. A static frame that was already presented can remain healthy even when `videoFresh` is false; stale frame freshness alone does not establish blur or stutter.

## Alternatives considered

- Mark every stale or absent submission as degraded: this would misclassify a static desktop, which may legitimately stop sending new frames.
- Keep diagnostics presence as a healthy signal: this allows connected sessions with decoded-but-never-presented frames to appear successful.
- Treat every missing presentation as a failure: a newly opened or temporarily hidden viewer may not yet have a frame to present, so `unknown` is more accurate when no frames were decoded.
- Infer visibility from decoded frames: hidden windows can still receive and decode packets, so window visibility is collected independently from renderer counters.
- Rely only on `open_window` to present a macOS viewer: in the live Agent session the native window remained hidden, so new viewers now use GPUI's platform activation path.

## Testing

Added health-summary coverage for missing frame evidence (`unknown`), decoded-but-never-presented frames (`degraded`), hidden windows (`degraded`), and an old but previously presented static frame (`healthy` with `videoFresh=false`). Agent API tests passed (7 passed), as did `cargo build --locked -p vnt-remote`, `cargo fmt --all -- --check`, and `git diff --check`. After restarting the local debug executable, the direct 1920×1080 H.264/QSV session reports `windowVisible=true`, submits frames, and correctly returns to 0 FPS/0 bitrate when the desktop is idle; a representative user-driven motion sample is still pending.

## Consequences

Agents can distinguish a live control connection from a viewer that has actually put video on screen without treating static content as a frame-rate fault, and can tell a hidden window from a visible render failure. The code changes affect the local Agent API only after the updated application is rebuilt and launched; this does not by itself establish that the remote video stream is fluid under motion.
