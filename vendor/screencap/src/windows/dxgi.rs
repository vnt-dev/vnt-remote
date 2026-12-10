use crate::windows::common::Grabber;
use crate::windows::monitor::Monitor;
use crate::Region;
use std::io;
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

pub struct ScreenGrabber {
    cursor_embedded:bool,
    native: super::native::NativePool,
    duplication: Option<IDXGIOutputDuplication>,
    output: IDXGIOutput1,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<ID3D11Texture2D>,
    staging_key: (u32, u32, i32),
}

impl ScreenGrabber {
    pub fn new(monitor: &Monitor) -> io::Result<Self> {
        unsafe {
            // GDI monitor indices are not DXGI output indices, and the selected
            // monitor may belong to a different GPU than the default adapter.
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut selected = None;
            let mut adapter_index = 0;
            while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
                let mut output_index = 0;
                while let Ok(output) = adapter.EnumOutputs(output_index) {
                    if output.GetDesc()?.Monitor == monitor.h_monitor() {
                        selected = Some((adapter.clone(), output.cast::<IDXGIOutput1>()?));
                        break;
                    }
                    output_index += 1;
                }
                if selected.is_some() {
                    break;
                }
                adapter_index += 1;
            }
            let (adapter, output) = selected.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "Selected monitor has no DXGI output",
                )
            })?;
            let mut device = None;
            let mut context = None;

            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;

            let device = device.ok_or_else(|| io::Error::other("No D3D11 device"))?;
            let context = context.ok_or_else(|| io::Error::other("No D3D11 context"))?;

            let duplication = output.DuplicateOutput(&device)?;
            Ok(Self {
                cursor_embedded:true,
                duplication: Some(duplication),
                output,
                device,
                context,
                staging: None,
                native: Default::default(),
                staging_key: (0, 0, 0),
            })
        }
    }
    fn next_texture(&mut self) -> io::Result<Option<(ID3D11Texture2D, DxgiFrameGuard, bool)>> {
        unsafe {
            if self.duplication.is_none() {
                self.duplication = Some(self.output.DuplicateOutput(&self.device)?);
            }
            let duplication = self.duplication.as_ref().unwrap();
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_resource = None;

            if let Err(error) =
                duplication.AcquireNextFrame(0, &mut frame_info, &mut desktop_resource)
            {
                if error.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(None); // An idle desktop is not a failed capture session.
                }
                if error.code() == DXGI_ERROR_ACCESS_LOST {
                    // DWM/fullscreen transitions invalidate duplication, not
                    // necessarily the desktop, device or video format. Release
                    // it and reopen on the next paced capture tick. Real desktop
                    // switches remain scoped by DesktopCapture's before/after
                    // checks; do not publish cached pixels across this boundary.
                    self.invalidate_duplication();
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "DXGI duplication is reopening"));
                }
                return Err(error.into());
            }
            let guard = DxgiFrameGuard(duplication.clone());
            // DXGI reports whether the pointer is supplied separately. When it
            // is part of the desktop bitmap the controller must not draw it twice.
            if frame_info.LastMouseUpdateTime != 0 {self.cursor_embedded=!frame_info.PointerPosition.Visible.as_bool();}

            let desktop_resource = desktop_resource
                .ok_or_else(|| io::Error::other("Failed to acquire desktop resource"))?;

            let desktop_texture: ID3D11Texture2D = desktop_resource.cast()?;
            Ok(Some((desktop_texture, guard, frame_info.LastPresentTime != 0)))
        }
    }
    fn invalidate_duplication(&mut self) {
        self.duplication = None;
        self.cursor_embedded = true;
        self.native = Default::default();
        self.staging = None;
        self.staging_key = (0, 0, 0);
    }
    pub fn next_native_frame(&mut self) -> io::Result<std::sync::Arc<super::NativeFrame>> {
        self.native.retire();
        if let Some((texture, _guard, pixels_updated)) = self.next_texture()? {
            if !pixels_updated {
                // DXGI also wakes for a separately reported pointer update.
                if let Ok(previous) = self.native.latest() {
                    return Ok(previous);
                }
            }
            self.native
                .copy(&self.device, &self.context, &texture, None)
        } else {
            self.native.latest()
        }
    }
    pub fn cursor_embedded(&self)->bool{self.cursor_embedded}
}
impl Grabber for ScreenGrabber {
    fn get_device(&self) -> &ID3D11Device {
        &self.device
    }

    fn get_context(&self) -> &ID3D11DeviceContext {
        &self.context
    }
    fn next_frame_impl(
        &mut self,
        buf: &mut [u8],
        region: Option<Region>,
    ) -> io::Result<(usize, u32, u32)> {
        if let Some((texture, _guard, _)) = self.next_texture()? {
            let (desc, width, height) = self.get_desc(&texture, None)?;
            let key = (width, height, desc.Format.0);
            if self.staging.is_none() || self.staging_key != key {
                self.staging = Some(self.create_texture2d(desc)?);
                self.staging_key = key;
            }
            unsafe {
                self.context
                    .CopyResource(self.staging.as_ref().unwrap(), &texture);
            }
        }
        let staging = self.staging.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "waiting for first DXGI frame")
        })?;
        self.read_resource(staging, region, self.staging_key.0, self.staging_key.1, buf)
    }
}
struct DxgiFrameGuard(IDXGIOutputDuplication);
impl Drop for DxgiFrameGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, time::{Duration, Instant}};

    fn frame(grabber: &mut ScreenGrabber) -> Arc<super::super::NativeFrame> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match grabber.next_native_frame() {
                Ok(frame) => return frame,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("DXGI recovery did not produce a frame: {error}"),
            }
        }
    }

    #[test]
    #[ignore = "requires a real interactive Windows desktop and D3D11"]
    fn duplication_reopens_without_reusing_pixels_from_the_invalidated_source() {
        // Service capture binds its fresh worker to the active desktop before
        // enumerating outputs. Reproduce that boundary in this libtest thread.
        #[link(name = "user32")]
        unsafe extern "system" {
            fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> isize;
            fn SetThreadDesktop(desktop: isize) -> i32;
            fn CloseDesktop(desktop: isize) -> i32;
        }
        struct Desktop(isize);
        impl Drop for Desktop {
            fn drop(&mut self) { unsafe { CloseDesktop(self.0); } }
        }
        let desktop = Desktop(unsafe { OpenInputDesktop(0, 0, 0x01FF) });
        assert_ne!(desktop.0, 0, "{}", io::Error::last_os_error());
        assert_ne!(unsafe { SetThreadDesktop(desktop.0) }, 0, "{}", io::Error::last_os_error());
        let mut capture = Monitor::all().unwrap().into_iter().find_map(|monitor| {
            match ScreenGrabber::new(&monitor) {
                Ok(capture) => {
                    eprintln!("DXGI acceptance on monitor {}", monitor.index());
                    Some(capture)
                }
                Err(error) => {
                    eprintln!("DXGI monitor {} unavailable: {error}", monitor.index());
                    None
                }
            }
        }).expect("an attached display supporting DXGI duplication");
        let mut previous = frame(&mut capture);
        for _ in 0..5 {
            capture.invalidate_duplication();
            assert!(capture.duplication.is_none());
            assert_eq!(capture.native.latest().unwrap_err().kind(), io::ErrorKind::WouldBlock);
            let recovered = frame(&mut capture);
            assert!(!Arc::ptr_eq(&previous, &recovered));
            assert!(recovered.width > 0 && recovered.height > 0);
            assert!(!recovered.cpu_pixels().unwrap().is_empty());
            previous = recovered;
        }
    }
}
