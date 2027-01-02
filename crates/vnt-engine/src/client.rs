//! Desktop controller adapters. Protocol/session logic is shared with Android.
use crate::EventSink;
use std::sync::Arc;
use tokio::sync::mpsc;
pub use vnt_client::screens;
pub use vnt_client::ClientHandle;
pub use vnt_client::{
    send_input, send_input_events, send_screen_input_events, validate_fec, validate_welcome,
    ClientSessionInfo, ConnectParams, InputArg, ScreenInputTarget,
};
use vnt_proto::{control::ControlMessage, pb};
pub async fn connect_split(
    sink: Arc<dyn EventSink>,
    params: ConnectParams,
    clipboard: Arc<crate::clipboard::ClipboardService>,
) -> Result<(ClientHandle, ClientSessionInfo), String> {
    connect_prepared(sink, params, clipboard, None).await
}
pub async fn connect_prepared(
    sink: Arc<dyn EventSink>,
    params: ConnectParams,
    clipboard: Arc<crate::clipboard::ClipboardService>,
    prepared: Option<vnt_net::overlay::Prepared>,
) -> Result<(ClientHandle, ClientSessionInfo), String> {
    connect_with_media(sink, params, clipboard, prepared, None).await
}

pub async fn connect_with_media(
    sink: Arc<dyn EventSink>,
    params: ConnectParams,
    clipboard: Arc<crate::clipboard::ClipboardService>,
    prepared: Option<vnt_net::overlay::Prepared>,
    media: Option<Arc<dyn vnt_client::bridge::MediaSink>>,
) -> Result<(ClientHandle, ClientSessionInfo), String> {
    connect_with_media_and_cancel(
        sink,
        params,
        clipboard,
        prepared,
        media,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
}

pub async fn connect_with_media_and_cancel(
    sink: Arc<dyn EventSink>,
    params: ConnectParams,
    clipboard: Arc<crate::clipboard::ClipboardService>,
    prepared: Option<vnt_net::overlay::Prepared>,
    media: Option<Arc<dyn vnt_client::bridge::MediaSink>>,
    cancelled: tokio_util::sync::CancellationToken,
) -> Result<(ClientHandle, ClientSessionInfo), String> {
    let outputs = vnt_client::platform::Outputs {
        client_name: "vnt-remote native".into(),
        media,
        audio: Arc::new(DesktopAudio),
    };
    let (handle, info) = vnt_client::connect_with_cancel(
        sink,
        params,
        Arc::new(DesktopClipboard(clipboard)),
        outputs,
        prepared,
        cancelled,
    )
    .await?;
    Ok((handle, info))
}
struct DesktopClipboard(Arc<crate::clipboard::ClipboardService>);
struct Registration(crate::clipboard::ClipboardRegistration);
impl vnt_client::clipboard::ClipboardRegistration for Registration {
    fn key(&self) -> u64 {
        self.0.key()
    }
    fn is_enabled(&self) -> bool {
        self.0.is_enabled()
    }
}
impl vnt_client::clipboard::ClipboardService for DesktopClipboard {
    fn capabilities(&self) -> u32 {
        vnt_proto::platform_capabilities()
    }
    fn is_enabled(&self) -> bool {
        self.0.is_enabled()
    }
    fn session_enabled(&self, key: u64) -> bool {
        self.0.session_enabled(key)
    }
    fn set_session_enabled(&self, key: u64, enabled: bool) -> bool {
        self.0.set_session_enabled(key, enabled)
    }
    fn transport_changed(&self, key: u64, available: bool) {
        self.0.transport_changed(key, available)
    }
    fn control_changed(&self, key: u64, available: bool) {
        self.0.control_changed(key, available)
    }
    fn register(
        self: Arc<Self>,
        spec: vnt_client::clipboard::SessionSpec,
    ) -> Box<dyn vnt_client::clipboard::ClipboardRegistration> {
        Box::new(Registration(self.0.register(
            crate::clipboard::SessionSpec {
                capabilities: spec.capabilities,
                session_id: spec.session_id,
                file_tx: spec.file_tx,
                control_tx: spec.control_tx,
                in_rx: spec.in_rx,
                session_cancel: spec.session_cancel,
                sink: spec.sink,
                enabled: spec.enabled,
            },
        )))
    }
    fn dispatch<'a>(
        &'a self,
        key: u64,
        tx: mpsc::Sender<ControlMessage>,
        msg: ControlMessage,
    ) -> vnt_client::clipboard::Dispatch<'a> {
        Box::pin(async move { crate::clipboard::dispatch_inbound(&self.0, key, &tx, msg).await })
    }
}
struct DesktopAudio;
struct Playback(vnt_audio::Playback);
struct Sender(vnt_audio::PlaybackSender);
impl vnt_client::platform::AudioFactory for DesktopAudio {
    fn start(
        &self,
        device: Option<String>,
    ) -> Result<Box<dyn vnt_client::platform::AudioPlayback>, String> {
        Ok(Box::new(Playback(vnt_audio::Playback::start_on_device(
            device,
        )?)))
    }
}
impl vnt_client::platform::AudioPlayback for Playback {
    fn sender(&self) -> Arc<dyn vnt_client::platform::AudioSender> {
        Arc::new(Sender(self.0.sender()))
    }
}
impl vnt_client::platform::AudioSender for Sender {
    fn set_state(&self, state: pb::AudioState) {
        self.0.set_state(state)
    }
    fn send(&self, frame: pb::AudioFrame) {
        self.0.send(frame)
    }
    fn status(&self) -> vnt_client::platform::PlaybackStatus {
        let s = self.0.status();
        vnt_client::platform::PlaybackStatus {
            available: s.available,
            reason: s.reason,
            buffer_ms: s.buffer_ms,
        }
    }
}
