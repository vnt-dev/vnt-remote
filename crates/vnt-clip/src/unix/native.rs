use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
pub trait FileOperation: Send + Sync {
    fn ready(&self) -> std::result::Result<(), String> {
        Ok(())
    }

    fn read(&self, index: u32, offset: u64, length: u32) -> Result<Vec<u8>, String>;
    fn close(&self, index: u32);
    fn finish(&self, ok: bool, reason: &str);
}
pub trait FileProvider: Send + Sync {
    fn begin(&self) -> Result<Arc<dyn FileOperation>, String>;
    fn available(&self) -> bool;
}
pub type ImageValidity = Arc<dyn Fn() -> bool + Send + Sync>;
struct ListenerStop(AtomicBool);
impl Drop for ListenerStop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
#[derive(Clone)]
pub struct NativeClipboard {
    _stop: Arc<ListenerStop>,
}
impl NativeClipboard {
    pub fn start() -> Result<Self, String> {
        Self::start_with_updates().map(|(s, _)| s)
    }
    pub fn start_with_updates() -> Result<(Self, mpsc::Receiver<()>), String> {
        let (tx, rx) = mpsc::sync_channel(1);
        let stop = Arc::new(ListenerStop(AtomicBool::new(false)));
        let done = Arc::downgrade(&stop);
        std::thread::Builder::new()
            .name("pasteboard-listener".into())
            .spawn(move || {
                let mut previous = crate::win::sequence_number();
                while done.upgrade().is_some_and(|s| !s.0.load(Ordering::Acquire)) {
                    let sequence = crate::win::sequence_number();
                    if previous != sequence {
                        previous = sequence;
                        if matches!(tx.try_send(()), Err(mpsc::TrySendError::Disconnected(_))) {
                            break;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok((Self { _stop: stop }, rx))
    }
    #[cfg(target_os = "linux")]
    pub fn files(
        &self,
        _: Arc<vnt_proto::pb::ClipboardOffer>,
        _: Arc<dyn FileProvider>,
        _: u32,
    ) -> Result<(), String> {
        Err("Linux 剪贴板仅支持文本".into())
    }
    #[cfg(target_os = "linux")]
    pub fn image(
        &self,
        _: crate::image::PreparedImage,
        _: u32,
        _: ImageValidity,
    ) -> Result<(), String> {
        Err("Linux 剪贴板仅支持文本".into())
    }
    #[cfg(target_os = "macos")]
    pub fn files(
        &self,
        manifest: Arc<vnt_proto::pb::ClipboardOffer>,
        provider: Arc<dyn FileProvider>,
        sequence: u32,
    ) -> Result<(), String> {
        // Large batches remain available through the explicit Save command.
        if manifest.total_bytes > crate::files::PASTE_LIMIT {
            return Ok(());
        }
        let cache = Arc::new(crate::files::CachedFiles::new(manifest, provider));
        vnt_macos::clipboard_files(&cache.names(), sequence, cache)
    }
    #[cfg(target_os = "macos")]
    pub fn paste_files(
        &self,
        manifest: Arc<vnt_proto::pb::ClipboardOffer>,
        provider: Arc<dyn FileProvider>,
        valid: ImageValidity,
    ) -> Result<(), String> {
        if manifest.total_bytes > crate::files::PASTE_LIMIT {
            return Err("访达单次粘贴上限为 1 GiB，请分批拖入".into());
        }
        if !valid() {
            return Err("粘贴请求已取消或过期".into());
        }
        self.files(manifest, provider.clone(), crate::win::sequence_number())?;
        if !valid() || !provider.available() {
            return Err("文件剪贴板已替换或粘贴请求已过期".into());
        }
        vnt_input::paste_shortcut().map_err(|e| e.to_string())
    }
    #[cfg(target_os = "macos")]
    pub fn image(
        &self,
        image: crate::image::PreparedImage,
        sequence: u32,
        valid: ImageValidity,
    ) -> Result<(), String> {
        vnt_macos::clipboard_image(&image.png, sequence, || valid())
    }

    pub fn paste_text(&self, text: String, valid: ImageValidity) -> Result<(), String> {
        if !valid() {
            return Err("粘贴请求已取消或过期".into());
        }
        self.text(text, crate::win::sequence_number())?;
        if !valid() {
            return Err("粘贴请求已取消或过期".into());
        }
        vnt_input::paste_shortcut().map_err(|e| e.to_string())
    }
    pub fn text(&self, text: String, sequence: u32) -> Result<(), String> {
        if text.len() > vnt_proto::control::MAX_CLIPBOARD_TEXT {
            return Err("文本超过上限".into());
        }
        #[cfg(target_os = "linux")]
        return crate::win::write(&text, Some(sequence)).map_err(|e| e.to_string());
        #[cfg(target_os = "macos")]
        {
            let result = vnt_macos::json(6, &serde_json::json!({"sequence":sequence,"text":text}))?;
            if result != true {
                return Err("本机剪贴板已更新或文本写入失败".into());
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
impl vnt_macos::ClipboardFiles for crate::files::CachedFiles {
    fn paths(&self) -> Result<Vec<std::path::PathBuf>, String> {
        self.paste().map(|f| f.paths.clone())
    }
    fn available(&self) -> bool {
        self.available()
    }
}
