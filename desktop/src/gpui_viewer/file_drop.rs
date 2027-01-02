use super::{route_id, ScreenInputTarget, Viewer};
use crate::clipboard::PreparedFileDrop;
use gpui::{Context, ExternalPaths, Window};
use std::time::{Duration, Instant};

pub(super) enum Status {
    Preparing(Instant),
    Pasting(u32, Instant),
    Notice(String, Instant),
}

impl Status {
    fn notice(message: impl Into<String>) -> Self {
        Self::Notice(message.into(), Instant::now())
    }

    pub(super) fn message(&self) -> &str {
        match self {
            Self::Preparing(_) => "正在准备文件…",
            Self::Pasting(..) => "正在请求远端粘贴…",
            Self::Notice(message, _) => message,
        }
    }
}

impl Viewer {
    pub(super) fn drop_files(
        &mut self,
        paths: &ExternalPaths,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.paths().is_empty()
            || self.error.is_some()
            || self.latest.is_none()
            || matches!(
                self.file_drop,
                Some(Status::Preparing(_) | Status::Pasting(..))
            )
        {
            return;
        }
        let (Some(info), Some(route)) = (&self.info, self.route) else {
            return;
        };
        cx.notify();
        if info.view_only {
            self.file_drop = Some(Status::notice("仅观看模式无法上传文件"));
            return;
        }
        if !self.clipboard_enabled {
            self.file_drop = Some(Status::notice("请先开启剪贴板同步"));
            return;
        }
        if self.needs_screen_activation(route.stream_id) {
            self.file_drop = Some(Status::notice("请先单击激活此屏幕，再拖入文件"));
            return;
        }
        let Ok(key) = info.clipboard_connection_id.parse() else {
            self.file_drop = Some(Status::notice("剪贴板连接不可用"));
            return;
        };
        let started = Instant::now();
        self.file_drop = Some(Status::Preparing(started));
        let clipboard = self.app.state.clipboard.clone();
        let paths = paths.paths().to_vec();
        let task = tokio::task::spawn_blocking(move || clipboard.prepare_file_drop(key, &paths));
        cx.spawn(async move |view, cx| {
            let result = task.await.unwrap_or_else(|_| Err("文件准备失败".into()));
            let _ = view.update(cx, |view, cx| {
                // Losing focus, reconnecting or changing screens releases this drop.
                if !matches!(view.file_drop, Some(Status::Preparing(id)) if id == started) {
                    return;
                }
                let result = result.and_then(|files| view.send_file_drop(files, route));
                view.file_drop = Some(result.unwrap_or_else(Status::notice));
                cx.notify();
            });
        })
        .detach();
    }

    fn send_file_drop(
        &self,
        files: PreparedFileDrop,
        route: ScreenInputTarget,
    ) -> Result<Status, String> {
        let clients = self.app.state.client.lock().unwrap();
        let handle = self
            .connection(&clients)
            .and_then(|c| c.handle.as_ref())
            .ok_or("连接已断开")?;
        let screens = handle.screens.lock().unwrap();
        if self.error.is_some()
            || !handle.control_available()
            || !handle
                .screen_input_enabled
                .load(std::sync::atomic::Ordering::Acquire)
            || self.route.map(route_id) != Some(route_id(route))
            || screens.active_stream_id != route.stream_id
            || screens.revision != route.revision
        {
            return Err("远端屏幕已变化，请重新拖入文件".into());
        }
        drop(screens);
        match files.send(|key, manifest| handle.paste_files(key, manifest, route))? {
            Some(request) => Ok(Status::Pasting(request, Instant::now())),
            None => Ok(Status::notice("已发送文件清单，请在远端目标文件夹粘贴")),
        }
    }

    pub(super) fn refresh_file_drop(&mut self) -> bool {
        self.file_drop = match self.file_drop.as_ref() {
            Some(Status::Pasting(request, started)) => {
                let telemetry = self.telemetry.lock().unwrap();
                let ack = telemetry
                    .get("client://paste")
                    .filter(|ack| ack["requestId"] == *request);
                // Detached windows share the latest event, so a later receipt may replace ours.
                let message = match ack {
                    Some(ack) if ack["success"] == true => "远端已执行粘贴",
                    Some(ack) => ack["reason"].as_str().unwrap_or("远端粘贴失败"),
                    None if started.elapsed() > Duration::from_secs(6) => "请在远端检查粘贴结果",
                    None => return false,
                };
                Some(Status::notice(message))
            }
            Some(Status::Notice(_, created)) if created.elapsed() >= Duration::from_secs(5) => None,
            _ => return false,
        };
        true
    }
}
