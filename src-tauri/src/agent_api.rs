//! Local, machine-readable control plane for automation and AI agents.
//!
//! The endpoint is deliberately separate from the media WebSocket and from the
//! single-instance wake-up socket. It is local-only, bearer-token protected,
//! line-delimited JSON, and defaults to read-only operations.

use crate::{client::ConnectParams, gpui_viewer, AppState};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tauri::{AppHandle, Manager};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::Mutex,
};
use tokio_util::sync::CancellationToken;

pub const SCHEMA_VERSION: u32 = 1;
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_FRAME_PREVIEW_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    #[serde(default)]
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    token: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    jsonrpc: &'static str,
    id: Value,
    schema_version: u32,
    timestamp_us: u64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
}

#[derive(Debug, Serialize, Clone)]
struct ErrorBody {
    code: &'static str,
    message: String,
}

#[derive(Debug)]
struct AgentError {
    code: &'static str,
    message: String,
}

impl AgentError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone)]
struct Runtime {
    app: AppHandle,
    token: Arc<str>,
    dedupe: Arc<Mutex<HashMap<String, Value>>>,
    leases: Arc<Mutex<HashMap<String, ControlLease>>>,
    frame_requests: Arc<std::sync::Mutex<HashMap<String, std::time::Instant>>>,
}

#[derive(Clone, Debug)]
struct ControlLease {
    token: Arc<str>,
    expires_at: std::time::Instant,
}

struct Files {
    socket: Option<PathBuf>,
    manifest: PathBuf,
    token: PathBuf,
}

impl Drop for Files {
    fn drop(&mut self) {
        if let Some(socket) = &self.socket {
            let _ = fs::remove_file(socket);
        }
        let _ = fs::remove_file(&self.manifest);
        let _ = fs::remove_file(&self.token);
    }
}

/// Owns the local endpoint. Tauri stores this as managed state so it is
/// stopped before the process exits and its discovery files are removed.
pub struct AgentServer {
    cancel: CancellationToken,
    task: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    abort: tokio::task::AbortHandle,
    _files: Files,
}

impl AgentServer {
    pub fn start(app: AppHandle, app_data_dir: &Path) -> anyhow::Result<Self> {
        let directory = app_data_dir.join("agent");
        fs::create_dir_all(&directory)?;
        set_private_directory(&directory)?;

        let token = new_token()?;
        let token_path = directory.join("token");
        write_private_file(&token_path, token.as_bytes())?;

        #[cfg(unix)]
        let (listener, endpoint, socket_path) = {
            use std::os::unix::net::UnixListener as StdUnixListener;
            let socket_path = directory.join("control.sock");
            let _ = fs::remove_file(&socket_path);
            let listener = StdUnixListener::bind(&socket_path)?;
            set_private_file(&socket_path)?;
            listener.set_nonblocking(true)?;
            (
                Listener::Unix(listener),
                "unix://control.sock".to_string(),
                Some(socket_path),
            )
        };

        #[cfg(not(unix))]
        let (listener, endpoint, socket_path) = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
            listener.set_nonblocking(true)?;
            let address = listener.local_addr()?;
            (Listener::Tcp(listener), format!("tcp://{address}"), None)
        };

        let manifest_path = directory.join("agent.json");
        let manifest = json!({
            "schemaVersion": SCHEMA_VERSION,
            "protocol": "jsonl",
            "endpoint": endpoint,
            "tokenFile": "token",
            "pid": std::process::id(),
            "readOnlyDefault": true,
        });
        write_private_file(
            &manifest_path,
            serde_json::to_string_pretty(&manifest)?.as_bytes(),
        )?;

        let cancel = CancellationToken::new();
        let runtime = Runtime {
            app,
            token: Arc::from(token),
            dedupe: Arc::new(Mutex::new(HashMap::new())),
            leases: Arc::new(Mutex::new(HashMap::new())),
            frame_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
        };
        let task_cancel = cancel.clone();
        let task = tauri::async_runtime::spawn(async move {
            run_listener(listener, runtime, task_cancel).await;
        });
        let abort = task.inner().abort_handle();
        Ok(Self {
            cancel,
            task: Mutex::new(Some(task)),
            abort,
            _files: Files {
                socket: socket_path,
                manifest: manifest_path,
                token: token_path,
            },
        })
    }

    pub async fn stop(&self) {
        self.cancel.cancel();
        if let Some(mut task) = self.task.lock().await.take() {
            if tokio::time::timeout(Duration::from_secs(1), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

impl Drop for AgentServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.abort.abort();
    }
}

enum Listener {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener),
    #[cfg(not(unix))]
    Tcp(std::net::TcpListener),
}

enum Connection<S> {
    Stream(S),
}

async fn run_listener(listener: Listener, runtime: Runtime, cancel: CancellationToken) {
    match listener {
        #[cfg(unix)]
        Listener::Unix(listener) => {
            let listener = match tokio::net::UnixListener::from_std(listener) {
                Ok(listener) => listener,
                Err(error) => {
                    tracing::warn!(%error, "cannot register Agent Unix listener");
                    return;
                }
            };
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    result = listener.accept() => match result {
                        Ok((stream, _)) => {
                            let runtime = runtime.clone();
                            tokio::spawn(async move { handle_connection(Connection::Stream(stream), runtime).await; });
                        }
                        Err(error) => tracing::debug!(%error, "agent Unix socket accept failed"),
                    }
                }
            }
        }
        #[cfg(not(unix))]
        Listener::Tcp(listener) => {
            let listener = match tokio::net::TcpListener::from_std(listener) {
                Ok(listener) => listener,
                Err(error) => {
                    tracing::warn!(%error, "cannot register Agent TCP listener");
                    return;
                }
            };
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    result = listener.accept() => match result {
                        Ok((stream, _)) => {
                            let runtime = runtime.clone();
                            tokio::spawn(async move { handle_connection(Connection::Stream(stream), runtime).await; });
                        }
                        Err(error) => tracing::debug!(%error, "agent TCP accept failed"),
                    }
                }
            }
        }
    }
}

async fn handle_connection<S>(connection: Connection<S>, runtime: Runtime)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Connection::Stream(stream) = connection;
    let (read, mut write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    loop {
        line.clear();
        let Ok(read) = reader.read_line(&mut line).await else {
            break;
        };
        if read == 0 {
            break;
        }
        if read > MAX_REQUEST_BYTES {
            let response = response(
                Value::Null,
                Err(AgentError::new(
                    "REQUEST_TOO_LARGE",
                    "request exceeds 64 KiB",
                )),
            );
            let _ = write_response(&mut write, response).await;
            break;
        }
        let result = serde_json::from_str::<Request>(line.trim())
            .map_err(|error| AgentError::new("INVALID_REQUEST", error.to_string()))
            .and_then(|request| {
                if request.method.trim().is_empty() {
                    Err(AgentError::new("INVALID_REQUEST", "method is required"))
                } else {
                    Ok(request)
                }
            });
        let response = match result {
            Ok(request) => dispatch(request, &runtime).await,
            Err(error) => response(Value::Null, Err(error)),
        };
        if write_response(&mut write, response).await.is_err() {
            break;
        }
    }
}

async fn write_response<W>(write: &mut W, response: Response) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut bytes = serde_json::to_vec(&response).expect("agent response is serializable");
    bytes.push(b'\n');
    write.write_all(&bytes).await
}

async fn dispatch(request: Request, runtime: &Runtime) -> Response {
    let id = request.id.clone();
    if request.token != runtime.token.as_ref() {
        return response(
            id,
            Err(AgentError::new("UNAUTHENTICATED", "invalid agent token")),
        );
    }
    let dedupe_key = request
        .params
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty() && key.len() <= 128)
        .filter(|_| {
            matches!(
                request.method.as_str(),
                "session.open"
                    | "session.close"
                    | "session.input"
                    | "session.emergencyStop"
                    | "session.requestControl"
            )
        })
        .map(|key| format!("{}:{key}", request.method));
    if request.params.get("idempotencyKey").is_some() && dedupe_key.is_none() {
        return response(
            id,
            Err(AgentError::new(
                "INVALID_PARAMS",
                "idempotencyKey must contain 1-128 bytes",
            )),
        );
    }
    let result = if let Some(key) = &dedupe_key {
        let mut dedupe = runtime.dedupe.lock().await;
        if let Some(cached) = dedupe.get(key).cloned() {
            return response(id, Ok(cached));
        }
        let result = dispatch_method(&request.method, request.params, runtime).await;
        if let Ok(data) = &result {
            if dedupe.len() >= 256 {
                dedupe.clear();
            }
            dedupe.insert(key.clone(), data.clone());
        }
        result
    } else {
        dispatch_method(&request.method, request.params, runtime).await
    };
    response(id, result)
}

async fn dispatch_method(
    method: &str,
    params: Value,
    runtime: &Runtime,
) -> Result<Value, AgentError> {
    match method {
        "capabilities" => Ok(json!({
            "schemaVersion": SCHEMA_VERSION,
            "readOnlyDefault": true,
            "methods": [
                "capabilities",
                "profiles.list",
                "devices.list",
                "server.status",
                "sessions.list",
                "session.open",
                "session.requestControl",
                "session.health",
                "session.frame",
                "session.close",
                "session.input",
                "session.emergencyStop",
                "session.renewLease",
            ],
            "input": {"available": true, "default": "disabled", "requires": "controlLease"},
        })),
        "profiles.list" => {
            let state = runtime.app.state::<AppState>();
            serde_json::to_value(state.link.snapshot().await)
                .map_err(|error| AgentError::new("SERIALIZATION_FAILED", error.to_string()))
        }
        "devices.list" => {
            let state = runtime.app.state::<AppState>();
            let profiles = state.link.snapshot().await;
            let devices = profiles
                .iter()
                .flat_map(|profile| {
                    profile.status.devices.iter().map(move |device| {
                        json!({
                            "profileId": profile.config_id,
                            "profileName": profile.name,
                            "networkCode": profile.status.network_code,
                            "phase": profile.status.phase,
                            "id": device.id,
                            "name": device.name,
                            "connectionId": device.connection_id,
                            "direct": device.direct,
                        })
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({"profiles": profiles.len(), "devices": devices}))
        }
        "server.status" => {
            let state = runtime.app.state::<AppState>();
            let status = crate::commands::host_status(&runtime.app, &state)
                .await
                .map_err(|error| AgentError::new("SERVER_STATUS_FAILED", error))?;
            serde_json::to_value(status)
                .map_err(|error| AgentError::new("SERIALIZATION_FAILED", error.to_string()))
        }
        "sessions.list" => {
            let state = runtime.app.state::<AppState>();
            Ok(json!({"sessions": session_list(&state)}))
        }
        "session.health" => {
            let label = session_label(&params)?;
            let state = runtime.app.state::<AppState>();
            session_snapshot(&state, &label)
        }
        "session.frame" => dispatch_frame(params, runtime).await,
        "session.requestControl" => dispatch_request_control(params, runtime).await,
        "session.open" => {
            let wants_control = params
                .get("control")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let lease_ttl_ms = if wants_control {
                require_control_confirmation(&params)?;
                control_lease_ttl_ms(&params)
            } else {
                30_000
            };
            let value = if params.get("params").is_some() {
                params.get("params").cloned().unwrap_or(Value::Null)
            } else {
                params.clone()
            };
            let mut connect = normalize_connect_params(value)?;
            connect.clipboard_enabled = false;
            connect.audio_enabled = false;
            if connect.transport == vnt_proto::Transport::Vnt
                && (connect.server_config_id.is_none() || connect.server_node_id.is_none())
            {
                return Err(AgentError::new(
                    "INVALID_PARAMS",
                    "VNT sessions require serverConfigId and serverNodeId",
                ));
            }
            let state = runtime.app.state::<AppState>();
            let label = crate::commands::open_control_window_with_size(
                runtime.app.clone(),
                &state,
                connect,
                None,
            )
            .await
            .map_err(|error| AgentError::new("SESSION_OPEN_FAILED", error))?;
            let mut result = json!({"sessionId": label, "state": "connecting"});
            if wants_control {
                let lease = issue_control_lease(runtime, &label, lease_ttl_ms).await?;
                result["controlLease"] = json!({
                    "token": lease,
                    "expiresInMs": lease_ttl_ms,
                });
            }
            Ok(result)
        }
        "session.close" => {
            let label = session_label(&params)?;
            let state = runtime.app.state::<AppState>();
            let lease_revoked = runtime.leases.lock().await.remove(&label).is_some();
            tracing::info!(session_id = %label, lease_revoked, reason = "session_closed", "Agent control lease removed");
            runtime.frame_requests.lock().unwrap().remove(&label);
            state.close_control_window(&label);
            Ok(json!({"sessionId": label, "state": "closed"}))
        }
        "session.input" => dispatch_input(params, runtime).await,
        "session.emergencyStop" => dispatch_emergency_stop(params, runtime).await,
        "session.renewLease" => dispatch_renew_lease(params, runtime).await,
        _ => Err(AgentError::new(
            "METHOD_NOT_FOUND",
            format!("unknown method: {method}"),
        )),
    }
}

async fn dispatch_request_control(params: Value, runtime: &Runtime) -> Result<Value, AgentError> {
    require_control_confirmation(&params)?;
    let label = session_label(&params)?;
    let lease_ttl_ms = control_lease_ttl_ms(&params);
    {
        let state = runtime.app.state::<AppState>();
        let clients = state.client.lock().unwrap();
        let connection = clients
            .get(&label)
            .ok_or_else(|| AgentError::new("SESSION_NOT_FOUND", "session does not exist"))?;
        let handle = connection
            .handle
            .as_ref()
            .ok_or_else(|| AgentError::new("SESSION_NOT_READY", "session is still connecting"))?;
        if handle.is_closed() {
            return Err(AgentError::new("SESSION_CLOSED", "session is closed"));
        }
        let info = connection
            .info
            .as_ref()
            .ok_or_else(|| AgentError::new("SESSION_NOT_READY", "session is still connecting"))?;
        if info.view_only {
            return Err(AgentError::new("VIEW_ONLY", "remote host rejected control"));
        }
        if !handle.control_available() {
            return Err(AgentError::new(
                "CONTROL_UNAVAILABLE",
                "control channel is unavailable",
            ));
        }
    }
    let lease = issue_control_lease(runtime, &label, lease_ttl_ms).await?;
    Ok(json!({
        "sessionId": label,
        "state": "connected",
        "reused": true,
        "controlLease": {
            "token": lease,
            "expiresInMs": lease_ttl_ms,
        },
        "controlLeaseAvailable": true,
    }))
}

fn require_control_confirmation(params: &Value) -> Result<(), AgentError> {
    if params
        .get("confirm")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err(AgentError::new(
            "CONTROL_CONFIRMATION_REQUIRED",
            "set confirm=true to request a control lease",
        ))
    }
}

fn control_lease_ttl_ms(params: &Value) -> u64 {
    params
        .get("leaseTtlMs")
        .and_then(Value::as_u64)
        .unwrap_or(30_000)
        .clamp(1_000, 300_000)
}

async fn issue_control_lease(
    runtime: &Runtime,
    label: &str,
    lease_ttl_ms: u64,
) -> Result<String, AgentError> {
    let lease = new_token().map_err(|error| {
        AgentError::new(
            "LEASE_FAILED",
            format!("cannot create control lease: {error}"),
        )
    })?;
    let now = std::time::Instant::now();
    let expires_at = now + Duration::from_millis(lease_ttl_ms);
    let mut leases = runtime.leases.lock().await;
    let expired = if let Some(existing) = leases.get(label) {
        let expired = control_lease_expired(existing, now)?;
        if expired {
            leases.remove(label);
        }
        expired
    } else {
        false
    };
    leases.insert(
        label.to_owned(),
        ControlLease {
            token: Arc::from(lease.clone()),
            expires_at,
        },
    );
    drop(leases);
    if expired {
        reset_session_input(runtime, label);
    }
    tracing::info!(session_id = %label, lease_ttl_ms, "Agent control lease issued");
    spawn_lease_watchdog(
        runtime.clone(),
        label.to_owned(),
        lease.clone(),
        lease_ttl_ms,
    );
    Ok(lease)
}

fn control_lease_expired(
    lease: &ControlLease,
    now: std::time::Instant,
) -> Result<bool, AgentError> {
    if lease.expires_at > now {
        return Err(AgentError::new(
            "CONTROL_LEASE_ACTIVE",
            "a control lease is already active for this session",
        ));
    }
    Ok(true)
}

async fn dispatch_frame(params: Value, runtime: &Runtime) -> Result<Value, AgentError> {
    let label = session_label(&params)?;
    let max_width = frame_bound(&params, "maxWidth", 1280, 1920)?;
    let max_height = frame_bound(&params, "maxHeight", 720, 1080)?;
    let (renderer, stream_id) = {
        let state = runtime.app.state::<AppState>();
        let clients = state.client.lock().unwrap();
        let connection = clients
            .get(&label)
            .ok_or_else(|| AgentError::new("SESSION_NOT_FOUND", "session does not exist"))?;
        let renderer = connection
            .video
            .as_ref()
            .map(|video| video.renderer.clone())
            .ok_or_else(|| AgentError::new("SESSION_NOT_READY", "video is not ready"))?;
        let stream_id = match params.get("streamId") {
            Some(value) => value
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .filter(|id| *id > 0)
                .ok_or_else(|| AgentError::new("INVALID_PARAMS", "streamId is invalid"))?,
            None => connection
                .info
                .as_ref()
                .and_then(|info| info.screens.first())
                .and_then(|screen| screen["streamId"].as_u64())
                .and_then(|id| u32::try_from(id).ok())
                .unwrap_or(1),
        };
        (renderer, stream_id)
    };
    {
        let now = std::time::Instant::now();
        let mut requests = runtime.frame_requests.lock().unwrap();
        requests.retain(|_, requested_at| {
            now.saturating_duration_since(*requested_at) < Duration::from_secs(60)
        });
        if requests.get(&label).is_some_and(|requested_at| {
            now.saturating_duration_since(*requested_at) < Duration::from_secs(1)
        }) {
            return Err(AgentError::new(
                "FRAME_RATE_LIMITED",
                "request at most one frame preview per session per second",
            ));
        }
        requests.insert(label.clone(), now);
    }
    tauri::async_runtime::spawn_blocking(move || {
        let preview = renderer
            .preview_rgba8(stream_id, max_width, max_height)
            .map_err(|error| AgentError::new("FRAME_READBACK_FAILED", error.to_string()))?
            .ok_or_else(|| AgentError::new("FRAME_NOT_READY", "no decoded frame is available"))?;
        let image = encode_frame_png(preview.width, preview.height, &preview.rgba8)?;
        Ok(json!({
            "sessionId": label,
            "streamId": preview.stamp[0],
            "generation": preview.stamp[1],
            "epoch": preview.stamp[2],
            "sequence": preview.stamp[3],
            "cursorRevision": preview.stamp[4],
            "sourceWidth": preview.source_width,
            "sourceHeight": preview.source_height,
            "width": preview.width,
            "height": preview.height,
            "frameReceivedAgeMs": preview.received_age_ms,
            "held": preview.held,
            "mimeType": "image/png",
            "imageBase64": BASE64.encode(image),
        }))
    })
    .await
    .map_err(|error| AgentError::new("FRAME_READBACK_FAILED", error.to_string()))?
}

fn encode_frame_png(width: u32, height: u32, rgba8: &[u8]) -> Result<Vec<u8>, AgentError> {
    let expected = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(4))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or_else(|| AgentError::new("FRAME_ENCODE_FAILED", "frame dimensions overflow"))?;
    if width == 0 || height == 0 || expected != rgba8.len() {
        return Err(AgentError::new(
            "FRAME_ENCODE_FAILED",
            "RGBA frame dimensions do not match its pixel buffer",
        ));
    }
    let mut image = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut image, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|error| AgentError::new("FRAME_ENCODE_FAILED", error.to_string()))?;
        writer
            .write_image_data(rgba8)
            .map_err(|error| AgentError::new("FRAME_ENCODE_FAILED", error.to_string()))?;
    }
    if image.len() > MAX_FRAME_PREVIEW_BYTES {
        return Err(AgentError::new(
            "FRAME_TOO_LARGE",
            "PNG exceeds 8 MiB; request a smaller preview",
        ));
    }
    Ok(image)
}

fn frame_bound(
    params: &Value,
    name: &'static str,
    default: u32,
    maximum: u32,
) -> Result<u32, AgentError> {
    let Some(value) = params.get(name) else {
        return Ok(default);
    };
    let value = value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0 && *value <= maximum)
        .ok_or_else(|| {
            AgentError::new(
                "INVALID_PARAMS",
                format!("{name} must be an integer from 1 through {maximum}"),
            )
        })?;
    Ok(value)
}

fn session_label(params: &Value) -> Result<String, AgentError> {
    params
        .get("sessionId")
        .or_else(|| params.get("label"))
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty() && label.len() <= 128)
        .map(str::to_owned)
        .ok_or_else(|| AgentError::new("INVALID_PARAMS", "sessionId is required"))
}

async fn require_lease(
    runtime: &Runtime,
    label: &str,
    supplied: Option<&str>,
) -> Result<ControlLease, AgentError> {
    let mut leases = runtime.leases.lock().await;
    let result = validate_control_lease(leases.get(label), supplied, std::time::Instant::now());
    if let Err(error) = &result {
        tracing::debug!(session_id = %label, error_code = error.code, "Agent input lease validation failed");
        if error.code == "CONTROL_LEASE_EXPIRED" {
            leases.remove(label);
            drop(leases);
            reset_session_input(runtime, label);
        }
    }
    result
}

fn validate_control_lease(
    lease: Option<&ControlLease>,
    supplied: Option<&str>,
    now: std::time::Instant,
) -> Result<ControlLease, AgentError> {
    let Some(lease) = lease else {
        return Err(AgentError::new(
            "CONTROL_LEASE_REQUIRED",
            "request a control lease explicitly when opening the session",
        ));
    };
    if lease.expires_at <= now {
        return Err(AgentError::new(
            "CONTROL_LEASE_EXPIRED",
            "control lease expired",
        ));
    }
    if supplied != Some(lease.token.as_ref()) {
        return Err(AgentError::new(
            "CONTROL_LEASE_INVALID",
            "invalid control lease",
        ));
    }
    Ok(lease.clone())
}

async fn dispatch_input(params: Value, runtime: &Runtime) -> Result<Value, AgentError> {
    let label = session_label(&params)?;
    let _lease = require_lease(
        runtime,
        &label,
        params.get("controlLease").and_then(Value::as_str),
    )
    .await?;
    let events_value = params
        .get("events")
        .cloned()
        .ok_or_else(|| AgentError::new("INVALID_PARAMS", "events is required"))?;
    let events: Vec<crate::client::InputArg> = serde_json::from_value(events_value)
        .map_err(|error| AgentError::new("INVALID_PARAMS", error.to_string()))?;
    validate_agent_events(&events)?;
    let target = params
        .get("target")
        .cloned()
        .map(serde_json::from_value::<crate::client::ScreenInputTarget>)
        .transpose()
        .map_err(|error| AgentError::new("INVALID_PARAMS", error.to_string()))?;
    let state = runtime.app.state::<AppState>();
    let (tx, screens, view_only, available, enabled) = {
        let clients = state.client.lock().unwrap();
        let connection = clients
            .get(&label)
            .ok_or_else(|| AgentError::new("SESSION_NOT_FOUND", "session does not exist"))?;
        let handle = connection
            .handle
            .as_ref()
            .ok_or_else(|| AgentError::new("SESSION_NOT_READY", "session is still connecting"))?;
        (
            handle.control_tx.clone(),
            handle.screens.clone(),
            connection.info.as_ref().is_some_and(|info| info.view_only),
            handle.control_available(),
            handle
                .screen_input_enabled
                .load(std::sync::atomic::Ordering::Acquire),
        )
    };
    if view_only {
        return Err(AgentError::new("VIEW_ONLY", "remote host rejected control"));
    }
    if !available {
        return Err(AgentError::new(
            "CONTROL_UNAVAILABLE",
            "control channel is unavailable",
        ));
    }
    if !enabled {
        return Err(AgentError::new(
            "INPUT_DISABLED",
            "screen input is disabled",
        ));
    }
    crate::client::send_screen_input_events(&tx, events, &screens, target)
        .await
        .map_err(|error| AgentError::new("INPUT_FAILED", error))?;
    Ok(json!({"sessionId": label, "accepted": true}))
}

async fn dispatch_emergency_stop(params: Value, runtime: &Runtime) -> Result<Value, AgentError> {
    let label = session_label(&params)?;
    let state = runtime.app.state::<AppState>();
    let stopped = {
        let clients = state.client.lock().unwrap();
        let handle = clients
            .get(&label)
            .and_then(|connection| connection.handle.as_ref())
            .ok_or_else(|| AgentError::new("SESSION_NOT_FOUND", "session does not exist"))?;
        handle
            .reset_screen_input()
            .map_err(|error| AgentError::new("EMERGENCY_STOP_FAILED", error))?;
        true
    };
    let lease_revoked = runtime.leases.lock().await.remove(&label).is_some();
    tracing::info!(session_id = %label, lease_revoked, "Agent input emergency stop");
    Ok(json!({"sessionId": label, "stopped": stopped, "leaseRevoked": true}))
}

async fn dispatch_renew_lease(params: Value, runtime: &Runtime) -> Result<Value, AgentError> {
    let label = session_label(&params)?;
    let supplied = params
        .get("controlLease")
        .and_then(Value::as_str)
        .ok_or_else(|| AgentError::new("CONTROL_LEASE_REQUIRED", "controlLease is required"))?;
    let ttl_ms = params
        .get("leaseTtlMs")
        .and_then(Value::as_u64)
        .unwrap_or(30_000)
        .clamp(1_000, 300_000);
    let mut leases = runtime.leases.lock().await;
    let (expires_at, token) = leases
        .get(&label)
        .map(|lease| (lease.expires_at, lease.token.clone()))
        .ok_or_else(|| AgentError::new("CONTROL_LEASE_REQUIRED", "control lease is not active"))?;
    if expires_at <= std::time::Instant::now() {
        leases.remove(&label);
        drop(leases);
        tracing::info!(session_id = %label, reason = "renewal_after_expiry", "Agent control lease removed");
        reset_session_input(runtime, &label);
        return Err(AgentError::new(
            "CONTROL_LEASE_EXPIRED",
            "control lease expired",
        ));
    }
    if token.as_ref() != supplied {
        return Err(AgentError::new(
            "CONTROL_LEASE_INVALID",
            "invalid control lease",
        ));
    }
    let lease = leases.get_mut(&label).expect("lease checked above");
    lease.expires_at = std::time::Instant::now() + Duration::from_millis(ttl_ms);
    tracing::info!(session_id = %label, lease_ttl_ms = ttl_ms, "Agent control lease renewed");
    spawn_lease_watchdog(
        runtime.clone(),
        label.clone(),
        lease.token.to_string(),
        ttl_ms,
    );
    Ok(json!({"sessionId": label, "renewed": true, "expiresInMs": ttl_ms}))
}

fn spawn_lease_watchdog(runtime: Runtime, label: String, token: String, ttl_ms: u64) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(ttl_ms)).await;
        let should_reset = {
            let mut leases = runtime.leases.lock().await;
            let expired = leases.get(&label).is_some_and(|lease| {
                lease.token.as_ref() == token && lease.expires_at <= std::time::Instant::now()
            });
            if expired {
                leases.remove(&label);
            }
            expired
        };
        if should_reset {
            tracing::info!(session_id = %label, reason = "expired", "Agent control lease removed");
            reset_session_input(&runtime, &label);
        }
    });
}

fn reset_session_input(runtime: &Runtime, label: &str) {
    let state = runtime.app.state::<AppState>();
    let clients = state.client.lock().unwrap();
    if let Some(handle) = clients
        .get(label)
        .and_then(|connection| connection.handle.as_ref())
    {
        let _ = handle.reset_screen_input();
    }
}

fn validate_agent_events(events: &[crate::client::InputArg]) -> Result<(), AgentError> {
    if events.is_empty() || events.len() > 64 {
        return Err(AgentError::new(
            "INVALID_PARAMS",
            "events must contain 1-64 items",
        ));
    }
    for event in events {
        match event {
            crate::client::InputArg::MouseMove { x, y } => {
                if !x.is_finite()
                    || !y.is_finite()
                    || !(0.0..=1.0).contains(x)
                    || !(0.0..=1.0).contains(y)
                {
                    return Err(AgentError::new(
                        "INVALID_PARAMS",
                        "mouse coordinates must be normalized",
                    ));
                }
            }
            crate::client::InputArg::MouseRelative { total_x, total_y } => {
                if total_x.unsigned_abs() > 100_000 || total_y.unsigned_abs() > 100_000 {
                    return Err(AgentError::new(
                        "INVALID_PARAMS",
                        "relative movement is too large",
                    ));
                }
            }
            crate::client::InputArg::MouseButton { button, .. } if *button == 0 || *button > 5 => {
                return Err(AgentError::new("INVALID_PARAMS", "unknown mouse button"));
            }
            crate::client::InputArg::Wheel { dx, dy }
                if !dx.is_finite()
                    || !dy.is_finite()
                    || dx.abs() > 10_000.0
                    || dy.abs() > 10_000.0 =>
            {
                return Err(AgentError::new(
                    "INVALID_PARAMS",
                    "wheel delta is too large",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn session_list(state: &AppState) -> Vec<Value> {
    state
        .client
        .lock()
        .unwrap()
        .iter()
        .map(|(label, connection)| session_value(label, connection))
        .collect()
}

fn session_snapshot(state: &AppState, label: &str) -> Result<Value, AgentError> {
    let clients = state.client.lock().unwrap();
    let connection = clients
        .get(label)
        .ok_or_else(|| AgentError::new("SESSION_NOT_FOUND", "session does not exist"))?;
    Ok(session_value(label, connection))
}

fn session_value(label: &str, connection: &crate::connections::Connections) -> Value {
    let closed = connection
        .handle
        .as_ref()
        .is_some_and(|handle| handle.is_closed());
    let state = if closed {
        "closed"
    } else if connection.error.is_some() {
        "failed"
    } else if connection.info.is_some() {
        "connected"
    } else {
        "connecting"
    };
    let mut diagnostics = gpui_viewer::diagnostics_snapshot(label).unwrap_or_else(|| json!({}));
    if let Some(recorded_at) = diagnostics["recordedAtUs"].as_u64() {
        diagnostics["snapshotAgeUs"] =
            json!(vnt_proto::transport::now_us().saturating_sub(recorded_at));
    }
    let now_us = vnt_proto::transport::now_us();
    for field in ["lastDecodedAtUs", "lastSubmittedAtUs"] {
        if let Some(timestamp) = diagnostics["renderer"][field].as_u64() {
            let age_field = format!("{}AgeUs", field.trim_end_matches("AtUs"));
            diagnostics["renderer"][age_field] = json!(now_us.saturating_sub(timestamp));
        }
    }
    if let Some(minimized) = gpui_viewer::visibility().get(label) {
        if let Some(renderer) = diagnostics
            .get_mut("renderer")
            .and_then(Value::as_object_mut)
        {
            renderer.insert("windowVisible".into(), json!(!minimized));
        }
    }
    let control_available = connection
        .handle
        .as_ref()
        .is_some_and(|handle| handle.control_available());
    let health = health_summary(
        connection.info.is_some(),
        closed,
        control_available,
        &diagnostics,
    );
    let info = connection.info.as_ref().map(|info| {
        let mut info = serde_json::to_value(info).unwrap_or_else(|_| json!({}));
        sanitize_agent_value(&mut info);
        info
    });
    json!({
        "sessionId": label,
        "state": state,
        "closed": closed,
        "controlAvailable": control_available,
        "error": connection.error.as_deref().map(|error| json!({"code": session_error_code(error)})),
        "info": info,
        "diagnostics": diagnostics,
        "health": health,
    })
}

fn session_error_code(error: &str) -> &'static str {
    if error.contains("密码认证失败") || error.contains("认证失败") {
        "AUTH_FAILED"
    } else if error.contains("被拒绝") {
        "PEER_DENIED"
    } else if error.contains("超时") || error.contains("等待 Welcome") {
        "SESSION_TIMEOUT"
    } else if error.contains("目标设备已离线") || error.contains("服务端配置不存在")
    {
        "DEVICE_OFFLINE"
    } else if error.contains("连接已取消") || error.contains("远程窗口已关闭") {
        "SESSION_CANCELLED"
    } else {
        "SESSION_FAILED"
    }
}

fn sanitize_agent_value(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for key in [
                "token",
                "password",
                "encryptionPassword",
                "clipboardConnectionId",
            ] {
                object.remove(key);
            }
            for child in object.values_mut() {
                sanitize_agent_value(child);
            }
        }
        Value::Array(array) => {
            for child in array {
                sanitize_agent_value(child);
            }
        }
        _ => {}
    }
}

fn health_summary(
    connected: bool,
    closed: bool,
    control_available: bool,
    diagnostics: &Value,
) -> Value {
    let mut reasons = Vec::new();
    let mut degraded = false;
    let has_diagnostics = diagnostics.is_object() && diagnostics.get("recordedAtUs").is_some();
    let network = &diagnostics["network"];
    let renderer = &diagnostics["renderer"];
    let desktop = &diagnostics["desktop"];
    let loss = network["lossPermille"].as_u64();
    let feedback_frame_count = network["feedbackReceivedFrames"]
        .as_u64()
        .zip(network["feedbackLostFrames"].as_u64())
        .map(|(received, lost)| received.saturating_add(lost));
    let loss_sample_sufficient = feedback_frame_count.is_none_or(|frames| frames >= 10);
    let p95 = renderer["p95Ms"].as_u64();
    let queue = renderer["queueSize"].as_u64();
    let snapshot_age = diagnostics["snapshotAgeUs"].as_u64();
    let submitted_age = renderer["lastSubmittedAgeUs"].as_u64();
    let decoded_frames = renderer["frames"].as_u64();
    let displayed_frames = renderer["displayed"].as_u64();
    let window_visible = renderer["windowVisible"].as_bool();
    let has_presentation = displayed_frames.is_some_and(|frames| frames > 0)
        || renderer["lastSubmittedAtUs"].as_u64().is_some();
    let decoded_without_presentation =
        decoded_frames.is_some_and(|frames| frames > 0) && !has_presentation;
    let decoder_reason = renderer["reason"]
        .as_str()
        .filter(|reason| !reason.is_empty());
    if closed {
        reasons
            .push(json!({"code":"SESSION_CLOSED","severity":"error","detail":"session is closed"}));
    } else if !control_available && connected {
        degraded = true;
        reasons.push(json!({"code":"CONTROL_UNAVAILABLE","severity":"error","detail":"control channel is unavailable"}));
    }
    if let Some(loss) = loss.filter(|loss| *loss > 50 && loss_sample_sufficient) {
        degraded = true;
        reasons.push(json!({"code":"LOSS_HIGH","severity":"warning","detail":format!("lossPermille={loss}")}));
    }
    if let Some(p95) = p95.filter(|p95| *p95 > 100) {
        degraded = true;
        reasons.push(json!({"code":"LATENCY_HIGH","severity":"warning","detail":format!("receiveToSubmitP95Ms={p95}")}));
    }
    if let Some(queue) = queue.filter(|queue| *queue >= 6) {
        degraded = true;
        reasons.push(json!({"code":"RENDER_QUEUE_DEEP","severity":"warning","detail":format!("queueSize={queue}")}));
    }
    if let Some(reason) = decoder_reason.as_ref() {
        degraded = true;
        reasons.push(json!({"code":"DECODER_WARNING","severity":"warning","detail":reason}));
    }
    if window_visible == Some(false) {
        degraded = true;
        reasons.push(json!({"code":"VIEWER_WINDOW_HIDDEN","severity":"warning","detail":"remote viewer window is hidden or minimized"}));
    } else if decoded_without_presentation {
        degraded = true;
        reasons.push(json!({
            "code":"PRESENTATION_NOT_OBSERVED",
            "severity":"warning",
            "detail":format!("decodedFrames={}, displayedFrames={}", decoded_frames.unwrap_or_default(), displayed_frames.unwrap_or_default())
        }));
    } else if !has_presentation && connected && has_diagnostics {
        reasons.push(json!({"code":"PRESENTATION_UNKNOWN","severity":"info","detail":"no frame has been presented in this renderer generation"}));
    }
    if desktop["ready"].as_bool() == Some(false) {
        degraded = true;
        reasons.push(json!({"code":"REMOTE_DESKTOP_NOT_READY","severity":"warning","detail":desktop["reason"]}));
    }
    if let Some(age) = snapshot_age.filter(|age| *age > 2_000_000) {
        degraded = true;
        reasons.push(json!({"code":"DIAGNOSTICS_STALE","severity":"warning","detail":format!("snapshotAgeUs={age}")}));
    }
    let loss_check = if !loss_sample_sufficient {
        Value::Null
    } else {
        loss.map_or(Value::Null, |value| Value::Bool(value <= 50))
    };
    let status = if closed {
        "failed"
    } else if !connected {
        "unknown"
    } else if degraded {
        "degraded"
    } else if !has_diagnostics || !has_presentation {
        "unknown"
    } else {
        "healthy"
    };
    json!({
        "status": status,
        "reasons": reasons,
        "checks": {
            "control": if closed { Value::Bool(false) } else { Value::Bool(control_available) },
            "media": if has_diagnostics { Value::Bool(true) } else { Value::Null },
            "windowVisible": window_visible.map_or(Value::Null, Value::Bool),
            "presentation": if has_presentation { Value::Bool(true) } else if decoded_without_presentation { Value::Bool(false) } else { Value::Null },
            "videoFresh": submitted_age.map_or_else(|| if decoded_without_presentation { Value::Bool(false) } else { Value::Null }, |age| Value::Bool(age <= 2_000_000)),
            "lastSubmittedAgeUs": submitted_age,
            "decoder": if renderer["decoderName"].as_str().is_some() { Value::Bool(decoder_reason.is_none()) } else { Value::Null },
            "bitrate": Value::Null,
            "latency": p95.map_or(Value::Null, |value| Value::Bool(value <= 100)),
            "loss": loss_check,
        },
    })
}

fn normalize_connect_params(value: Value) -> Result<ConnectParams, AgentError> {
    let mut object = value
        .as_object()
        .cloned()
        .ok_or_else(|| AgentError::new("INVALID_PARAMS", "session params must be an object"))?;
    let defaults = json!({
        "encoderMode": "auto",
        "chromaSampling": "420",
        "hdr": false,
        "mouseMode": "absolute",
        "serverConfigId": null,
        "serverNodeId": null,
        "serverNetworkCode": null,
        "colorDepth": 24,
        "showWallpaper": true,
        "dragFullWindows": false,
        "fecEnabled": false,
        "resolutionMode": "none",
        "targetWidth": 0,
        "targetHeight": 0,
        "audioEnabled": false,
        "audioDeviceId": null,
        "transport": "hybrid",
        "password": "",
        "codecs": ["h264"],
        "hardwareCodecs": [],
        "fps": 60,
        "bitrateKbps": 30000,
        "clipboardEnabled": false,
    });
    if let Some(defaults) = defaults.as_object() {
        for (key, default) in defaults {
            object.entry(key.clone()).or_insert_with(|| default.clone());
        }
    }
    serde_json::from_value(Value::Object(object))
        .map_err(|error| AgentError::new("INVALID_PARAMS", error.to_string()))
}

fn response(id: Value, result: Result<Value, AgentError>) -> Response {
    match result {
        Ok(data) => Response {
            jsonrpc: "2.0",
            id,
            schema_version: SCHEMA_VERSION,
            timestamp_us: vnt_proto::transport::now_us(),
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => Response {
            jsonrpc: "2.0",
            id,
            schema_version: SCHEMA_VERSION,
            timestamp_us: vnt_proto::transport::now_us(),
            ok: false,
            data: None,
            error: Some(ErrorBody {
                code: error.code,
                message: error.message,
            }),
        },
    }
}

fn new_token() -> anyhow::Result<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn set_private_directory(path: &Path) -> anyhow::Result<()> {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn set_private_file(path: &Path) -> anyhow::Result<()> {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    set_private_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_token_is_unguessable_shape() {
        let token = new_token().unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn connect_defaults_are_agent_safe() {
        let params = normalize_connect_params(json!({
            "host": "127.0.0.1",
            "port": 29875,
        }))
        .unwrap();
        assert!(!params.clipboard_enabled);
        assert!(!params.audio_enabled);
        assert_eq!(params.fps, 60);
        assert_eq!(params.bitrate_kbps, 30000);
    }

    #[test]
    fn malformed_session_label_is_rejected() {
        assert!(session_label(&json!({})).is_err());
        assert!(session_label(&json!({"sessionId": ""})).is_err());
        assert_eq!(
            session_label(&json!({"sessionId": "remote-1"})).unwrap(),
            "remote-1"
        );
    }

    #[test]
    fn control_requests_require_confirmation_and_clamp_lease_ttl() {
        assert_eq!(
            require_control_confirmation(&json!({})).unwrap_err().code,
            "CONTROL_CONFIRMATION_REQUIRED"
        );
        assert!(require_control_confirmation(&json!({"confirm": true})).is_ok());
        assert_eq!(control_lease_ttl_ms(&json!({"leaseTtlMs": 1})), 1_000);
        assert_eq!(
            control_lease_ttl_ms(&json!({"leaseTtlMs": 999_999})),
            300_000
        );
        assert_eq!(control_lease_ttl_ms(&json!({})), 30_000);
    }

    #[test]
    fn active_control_lease_is_not_replaced_but_expired_one_can_be_reused() {
        let now = std::time::Instant::now();
        let active = ControlLease {
            token: Arc::from("active"),
            expires_at: now + Duration::from_secs(1),
        };
        assert_eq!(
            control_lease_expired(&active, now).unwrap_err().code,
            "CONTROL_LEASE_ACTIVE"
        );
        let expired = ControlLease {
            token: Arc::from("expired"),
            expires_at: now,
        };
        assert!(control_lease_expired(&expired, now).unwrap());
    }

    #[test]
    fn responses_have_stable_schema_and_error_codes() {
        let value = serde_json::to_value(response(
            json!(7),
            Err(AgentError::new("METHOD_NOT_FOUND", "missing")),
        ))
        .unwrap();
        assert_eq!(value["schemaVersion"], SCHEMA_VERSION);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "METHOD_NOT_FOUND");
    }

    #[test]
    fn health_requires_presentation_evidence_without_penalizing_static_frames() {
        let connecting = health_summary(false, false, false, &json!({}));
        assert_eq!(connecting["status"], "unknown");
        let no_frame_evidence = health_summary(
            true,
            false,
            true,
            &json!({
                "recordedAtUs": 1,
                "network": {"lossPermille": 0},
                "renderer": {"frames": 0, "displayed": 0}
            }),
        );
        assert_eq!(no_frame_evidence["status"], "unknown");
        assert_eq!(no_frame_evidence["checks"]["presentation"], Value::Null);

        let decoded_but_never_presented = health_summary(
            true,
            false,
            true,
            &json!({
                "recordedAtUs": 1,
                "network": {"lossPermille": 0},
                "renderer": {"decoderName": "FFmpeg software", "frames": 258, "displayed": 0, "windowVisible": true}
            }),
        );
        assert_eq!(decoded_but_never_presented["status"], "degraded");
        assert_eq!(
            decoded_but_never_presented["reasons"][0]["code"],
            "PRESENTATION_NOT_OBSERVED"
        );
        assert_eq!(decoded_but_never_presented["checks"]["presentation"], false);

        let hidden_viewer = health_summary(
            true,
            false,
            true,
            &json!({
                "recordedAtUs": 1,
                "network": {"lossPermille": 0},
                "renderer": {"frames": 0, "displayed": 0, "windowVisible": false}
            }),
        );
        assert_eq!(hidden_viewer["status"], "degraded");
        assert_eq!(hidden_viewer["reasons"][0]["code"], "VIEWER_WINDOW_HIDDEN");
        assert_eq!(hidden_viewer["checks"]["windowVisible"], false);

        let static_frame = health_summary(
            true,
            false,
            true,
            &json!({
                "recordedAtUs": 1,
                "network": {"lossPermille": 0},
                "renderer": {
                    "decoderName": "VideoToolbox",
                    "frames": 1,
                    "displayed": 1,
                    "windowVisible": true,
                    "lastSubmittedAtUs": 1,
                    "lastSubmittedAgeUs": 10_000_000
                }
            }),
        );
        assert_eq!(static_frame["status"], "healthy");
        assert_eq!(static_frame["checks"]["presentation"], true);
        assert_eq!(static_frame["checks"]["videoFresh"], false);
    }

    #[test]
    fn health_marks_small_loss_samples_unknown_but_large_samples_actionable() {
        let small_sample = health_summary(
            true,
            false,
            true,
            &json!({
                "recordedAtUs": 1,
                "snapshotAgeUs": 0,
                "network": {
                    "lossPermille": 666,
                    "feedbackReceivedFrames": 1,
                    "feedbackLostFrames": 2,
                    "feedbackIntervalMs": 1000,
                    "feedbackAgeMs": 100
                },
                "renderer": {
                    "frames": 1,
                    "displayed": 1,
                    "windowVisible": true,
                    "lastSubmittedAgeUs": 1000
                }
            }),
        );
        assert_eq!(small_sample["status"], "healthy");
        assert_eq!(small_sample["checks"]["loss"], Value::Null);
        assert!(small_sample["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .all(|reason| reason["code"] != "LOSS_HIGH"));

        let large_sample = health_summary(
            true,
            false,
            true,
            &json!({
                "recordedAtUs": 1,
                "snapshotAgeUs": 0,
                "network": {
                    "lossPermille": 200,
                    "feedbackReceivedFrames": 8,
                    "feedbackLostFrames": 2,
                    "feedbackIntervalMs": 1000,
                    "feedbackAgeMs": 100
                },
                "renderer": {
                    "frames": 1,
                    "displayed": 1,
                    "windowVisible": true,
                    "lastSubmittedAgeUs": 1000
                }
            }),
        );
        assert_eq!(large_sample["status"], "degraded");
        assert_eq!(large_sample["checks"]["loss"], false);
        assert_eq!(large_sample["reasons"][0]["code"], "LOSS_HIGH");
    }

    #[test]
    fn input_validation_rejects_out_of_bounds_agent_events() {
        assert!(
            validate_agent_events(&[crate::client::InputArg::MouseMove { x: 1.1, y: 0.5 }])
                .is_err()
        );
        assert!(validate_agent_events(&[crate::client::InputArg::Wheel {
            dx: 20_000.0,
            dy: 0.0,
        }])
        .is_err());
        assert!(
            validate_agent_events(&[crate::client::InputArg::MouseMove { x: 0.5, y: 0.5 }]).is_ok()
        );
    }

    #[test]
    fn frame_preview_dimensions_are_bounded() {
        assert_eq!(
            frame_bound(&json!({}), "maxWidth", 1280, 1920).unwrap(),
            1280
        );
        assert_eq!(
            frame_bound(&json!({"maxHeight": 1080}), "maxHeight", 720, 1080).unwrap(),
            1080
        );
        assert!(frame_bound(&json!({"maxWidth": 0}), "maxWidth", 1280, 1920).is_err());
        assert!(frame_bound(&json!({"maxWidth": 1921}), "maxWidth", 1280, 1920).is_err());
        assert!(frame_bound(&json!({"maxWidth": 3.5}), "maxWidth", 1280, 1920).is_err());
    }

    #[test]
    fn frame_preview_png_round_trips_rgba_pixels() {
        let pixels = [255, 0, 127, 255, 0, 50, 255, 200];
        let encoded = encode_frame_png(2, 1, &pixels).unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(encoded));
        let mut reader = decoder.read_info().unwrap();
        let mut output = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut output).unwrap();
        assert_eq!((info.width, info.height), (2, 1));
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(&output[..info.buffer_size()], &pixels);
        assert_eq!(
            encode_frame_png(1, 1, &[255, 0, 0]).unwrap_err().code,
            "FRAME_ENCODE_FAILED"
        );
    }

    #[test]
    fn requested_control_lease_remains_valid_until_its_deadline() {
        let issued_at = std::time::Instant::now();
        let lease = ControlLease {
            token: Arc::from("test-control-token"),
            expires_at: issued_at + Duration::from_secs(60),
        };
        assert!(validate_control_lease(
            Some(&lease),
            Some("test-control-token"),
            issued_at + Duration::from_secs(15)
        )
        .is_ok());
        assert_eq!(
            validate_control_lease(
                Some(&lease),
                Some("test-control-token"),
                issued_at + Duration::from_secs(60)
            )
            .unwrap_err()
            .code,
            "CONTROL_LEASE_EXPIRED"
        );
        assert_eq!(
            validate_control_lease(Some(&lease), Some("wrong-token"), issued_at)
                .unwrap_err()
                .code,
            "CONTROL_LEASE_INVALID"
        );
        assert_eq!(
            validate_control_lease(None, Some("test-control-token"), issued_at)
                .unwrap_err()
                .code,
            "CONTROL_LEASE_REQUIRED"
        );
    }

    #[test]
    fn session_output_sanitizer_removes_internal_credentials_recursively() {
        let mut value = json!({
            "token": "media-token",
            "password": "remote-password",
            "info": {"clipboardConnectionId": "secret-id", "width": 1920},
            "safe": true,
        });
        sanitize_agent_value(&mut value);
        assert!(value.get("token").is_none());
        assert!(value.get("password").is_none());
        assert!(value["info"].get("clipboardConnectionId").is_none());
        assert_eq!(value["info"]["width"], 1920);
    }
}
