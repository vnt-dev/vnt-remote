use super::{control, Viewer};
use gpui::{prelude::*, *};
use vnt_proto::{CAP_FILES, CAP_IMAGE, CAP_TEXT};

impl Viewer {
    fn toggle_clipboard(&mut self, cx: &mut Context<Self>) {
        self.release();
        let result = self
            .info
            .as_ref()
            .ok_or_else(|| "连接已断开".to_owned())
            .and_then(|info| {
                crate::commands::client_set_clipboard_enabled(
                    &self.app,
                    info.clipboard_connection_id.clone(),
                    !self.clipboard_enabled,
                )
            });
        self.clipboard_message = result.err().unwrap_or_default();
        self.update_video();
        cx.notify();
    }

    pub(super) fn clipboard_menu(&self, cx: &mut Context<Self>) -> Div {
        let info = self.info.as_ref();
        let capabilities = info.map_or(0, |info| info.capabilities);
        let supported = capabilities & (CAP_TEXT | CAP_IMAGE | CAP_FILES) != 0;
        let allowed = info.is_some_and(|info| !info.view_only) && supported;
        let formats = [(CAP_TEXT, "文本"), (CAP_IMAGE, "图片"), (CAP_FILES, "文件")]
            .into_iter()
            .filter_map(|(cap, label)| (capabilities & cap != 0).then_some(label))
            .collect::<Vec<_>>()
            .join("、");
        let description = if info.is_none() || self.error.is_some() {
            "连接已断开".to_owned()
        } else if info.is_some_and(|info| info.view_only) {
            "仅观看模式不共享剪贴板".to_owned()
        } else if !supported {
            "对端未允许共享剪贴板".to_owned()
        } else if self.clipboard_enabled {
            format!("正在双向共享{formats}，复制后可在另一端粘贴。")
        } else {
            format!("剪贴板共享已关闭，可共享{formats}。")
        };
        let panel = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .p_2()
            .bg(rgb(0x151922))
            .when(allowed && self.error.is_none(), |panel| {
                panel.child(control(
                    "toggle-clipboard",
                    if self.clipboard_enabled {
                        "关闭共享"
                    } else {
                        "开启共享"
                    },
                    cx.listener(|view, _, _, cx| view.toggle_clipboard(cx)),
                ))
            })
            .child(description)
            .when(!self.clipboard_message.is_empty(), |panel| {
                panel.child(
                    div()
                        .text_color(rgb(0xffb5a5))
                        .child(self.clipboard_message.clone()),
                )
            });
        #[cfg(target_os = "macos")]
        let panel = panel.when_some(self.clipboard_offer(), |panel, (connection, offer)| {
            panel.child(control(
                "save-file-offer",
                "剪贴板文件另存为…",
                cx.listener(move |view, _, _, cx| {
                    view.save_clipboard_files(connection.clone(), offer, cx);
                }),
            ))
        });
        panel
    }
}
