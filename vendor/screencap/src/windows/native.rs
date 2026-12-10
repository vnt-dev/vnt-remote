//! Immutable D3D11 capture copies. Only CPU consumers request a readback.
use std::{
    io,
    sync::{atomic::{AtomicU64, Ordering}, Arc, Mutex, OnceLock},
};
use windows::{
    core::Interface, Graphics::Capture::Direct3D11CaptureFrame, Win32::Graphics::Direct3D11::*,
    Win32::{Foundation::{CloseHandle, HANDLE}, Graphics::Dxgi::{IDXGIKeyedMutex, IDXGIResource1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE}},
};

#[derive(Debug)]
pub struct NativeFrame {
    texture: ID3D11Texture2D,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    query: ID3D11Query,
    shared: Option<SharedTexture>,
    held: Mutex<Option<CaptureLease>>,
    pixels: OnceLock<Result<Vec<u8>, String>>,
    content_id: u64,
    pub format: i32,
    pub width: u32,
    pub height: u32,
}
#[derive(Debug)]
struct SharedTexture { handle: HANDLE, mutex: IDXGIKeyedMutex }
impl Drop for SharedTexture {
    fn drop(&mut self) { unsafe { let _ = CloseHandle(self.handle); } }
}
struct KeyedGuard<'a>(&'a IDXGIKeyedMutex);
pub struct TextureRead<'a> { _guard: Option<KeyedGuard<'a>> }
impl Drop for KeyedGuard<'_> {
    fn drop(&mut self) { unsafe { let _ = self.0.ReleaseSync(0); } }
}
impl SharedTexture {
    fn lock(&self) -> io::Result<KeyedGuard<'_>> {
        // WAIT_TIMEOUT/WAIT_ABANDONED are nonnegative HRESULTs. The generated
        // Result wrapper alone would incorrectly treat them as acquired.
        let status = unsafe { (Interface::vtable(&self.mutex).AcquireSync)(self.mutex.as_raw(), 0, 20) };
        if status.0 != 0 { return Err(io::Error::other(format!("capture shared texture synchronization: {status:?}"))); }
        Ok(KeyedGuard(&self.mutex))
    }
}
#[derive(Debug)]
struct CaptureLease(Direct3D11CaptureFrame);
impl Drop for CaptureLease {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}
// D3D11 multithread protection is enabled before publication. The texture is
// immutable while shared; the WGC frame is closed only after its copy completes.
unsafe impl Send for NativeFrame {}
unsafe impl Sync for NativeFrame {}
impl NativeFrame {
    /// Identity of these pixels, independent of the pool slot that stores them.
    pub fn content_id(&self) -> u64 { self.content_id }
    /// Borrowed ID3D11Texture2D; retain this frame for the duration of submission.
    pub fn is_hdr(&self) -> bool { self.format == 10 }
    pub fn texture_ptr(&self) -> *mut std::ffi::c_void {
        self.texture.as_raw()
    }
    /// Process-local NT handle, owned by this frame. Consumers open it on their
    /// own D3D11 device and acquire key zero; it never leaves the native process.
    pub fn shared_handle(&self) -> *mut std::ffi::c_void {
        self.shared.as_ref().map_or(std::ptr::null_mut(), |s| s.handle.0)
    }
    /// Same-device GPU consumers must also participate in shared ownership.
    /// Keep the guard until all reads have been submitted to this context.
    pub fn lock_texture(&self) -> io::Result<TextureRead<'_>> {
        Ok(TextureRead { _guard: self.shared.as_ref().map(SharedTexture::lock).transpose()? })
    }
    fn completed(&self) -> bool {
        let mut done = 0u32;
        unsafe {
            self.context
                .GetData(&self.query, Some((&mut done as *mut u32).cast()), 4, 0)
                .is_err()
                || done != 0
                || self.device.GetDeviceRemovedReason().is_err()
        }
    }
    fn retire(&self) {
        if self.completed() {
            self.held.lock().unwrap().take();
        }
    }
    pub fn cpu_pixels(&self) -> io::Result<&[u8]> {
        self.pixels
            .get_or_init(|| self.readback().map_err(|e| e.to_string()))
            .as_ref()
            .map(|p| p.as_slice())
            .map_err(|e| io::Error::other(e.clone()))
    }
    pub fn has_cpu_pixels(&self) -> bool {
        self.pixels.get().is_some()
    }
    fn readback(&self) -> io::Result<Vec<u8>> {
        let _guard = self.shared.as_ref().map(SharedTexture::lock).transpose()?;
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.BindFlags = 0;
            desc.MiscFlags = 0;
            let mut staging = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.unwrap();
            self.context.CopyResource(&staging, &self.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let row = self.width as usize * 4;
            let mut pixels = vec![0; row * self.height as usize];
            for y in 0..self.height as usize {
                if self.is_hdr() {
                    let source=std::slice::from_raw_parts((mapped.pData as *const u16).add(y * mapped.RowPitch as usize / 2), self.width as usize * 4);
                    for (x,p) in source.chunks_exact(4).enumerate() {
                        let half=|bits:u16| -> f32 {
                            let sign=if bits&0x8000!=0 {-1.0} else {1.0};let exponent=((bits>>10)&31) as i32;let fraction=(bits&1023) as f32;
                            if exponent==31 { 0.0 } else if exponent==0 {sign*fraction*2.0f32.powi(-24)} else {sign*(1.0+fraction/1024.0)*2.0f32.powi(exponent-15)}
                        };
                        let channel=|bits:u16| -> u8 {
                            let v=(half(bits)*80.0/203.0).max(0.0);let v=(v*(1.0+v/24.267)/(1.0+v)).clamp(0.0,1.0);
                            let s=if v<=0.0031308 {12.92*v} else {1.055*v.powf(1.0/2.4)-0.055};(s*255.0).round() as u8
                        };
                        pixels[y*row+x*4..y*row+x*4+4].copy_from_slice(&[channel(p[2]),channel(p[1]),channel(p[0]),255]);
                    }
                    continue;
                }
                std::ptr::copy_nonoverlapping(
                    (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                    pixels.as_mut_ptr().add(y * row),
                    row,
                );
            }
            self.context.Unmap(&staging, 0);
            Ok(pixels)
        }
    }
}
impl Drop for NativeFrame {
    fn drop(&mut self) {
        // Teardown only; never synchronize the steady-state capture thread.
        while self.held.get_mut().unwrap().is_some() && !self.completed() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        self.held.get_mut().unwrap().take();
    }
}

#[derive(Default)]
pub(crate) struct NativePool {
    slots: Vec<Arc<NativeFrame>>,
    latest: Option<Arc<NativeFrame>>,
}
impl NativePool {
    pub fn retire(&self) {
        for frame in &self.slots {
            frame.retire();
        }
    }
    pub fn latest(&self) -> io::Result<Arc<NativeFrame>> {
        self.latest
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "waiting for native capture"))
    }
    pub fn copy(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
        held: Option<Direct3D11CaptureFrame>,
    ) -> io::Result<Arc<NativeFrame>> {
        let held = held.map(CaptureLease);
        unsafe {
            let multi: ID3D11Multithread = context.cast()?;
            let _ = multi.SetMultithreadProtected(true);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            for frame in &self.slots {
                frame.retire();
            }
            self.slots.retain(|f| {
                Arc::strong_count(f) > 1
                    || !f.completed()
                    || (f.width == desc.Width && f.height == desc.Height && f.format == desc.Format.0)
            });
            let index = self.slots.iter().position(|f| {
                Arc::strong_count(f) == 1
                    && f.completed()
                    && f.width == desc.Width
                    && f.height == desc.Height
                    && f.format == desc.Format.0
            });
            let index = if let Some(index) = index {
                index
            } else {
                if self.slots.len() >= 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "native capture pool busy",
                    ));
                }
                desc.Usage = D3D11_USAGE_DEFAULT;
                desc.CPUAccessFlags = 0;
                desc.MiscFlags = (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32;
                desc.BindFlags = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
                let shared_copy = (|| -> windows::core::Result<_> {
                    let mut copy = None;
                    device.CreateTexture2D(&desc, None, Some(&mut copy))?;
                    let copy = copy.unwrap();
                    let resource: IDXGIResource1 = copy.cast()?;
                    let mutex: IDXGIKeyedMutex = copy.cast()?;
                    let handle = resource.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0, windows::core::PCWSTR::null())?;
                    Ok((copy, Some(SharedTexture { handle, mutex })))
                })();
                let (copy, shared) = match shared_copy {
                    Ok(copy) => copy,
                    Err(_) => {
                        desc.MiscFlags = 0;
                        let mut copy = None;
                        device.CreateTexture2D(&desc, None, Some(&mut copy))?;
                        (copy.unwrap(), None)
                    }
                };
                let mut query = None;
                device.CreateQuery(
                    &D3D11_QUERY_DESC {
                        Query: D3D11_QUERY_EVENT,
                        MiscFlags: 0,
                    },
                    Some(&mut query),
                )?;
                self.slots.push(Arc::new(NativeFrame {
                    texture: copy,
                    device: device.clone(),
                    context: context.clone(),
                    query: query.unwrap(),
                    shared,
                    held: Mutex::new(None),
                    pixels: OnceLock::new(),
                    content_id: 0,
                    format: desc.Format.0,
                    width: desc.Width,
                    height: desc.Height,
                }));
                self.slots.len() - 1
            };
            let frame = Arc::get_mut(&mut self.slots[index]).unwrap();
            frame.pixels.take();
            *frame.held.get_mut().unwrap() = held;
            let _guard = frame.shared.as_ref().map(SharedTexture::lock).transpose()?;
            context.CopyResource(&frame.texture, texture);
            context.End(&frame.query);
            context.Flush();
            drop(_guard);
            static NEXT_CONTENT_ID: AtomicU64 = AtomicU64::new(1);
            frame.content_id = NEXT_CONTENT_ID.fetch_add(1, Ordering::Relaxed);
            let frame = self.slots[index].clone();
            self.latest = Some(frame.clone());
            Ok(frame)
        }
    }
}
