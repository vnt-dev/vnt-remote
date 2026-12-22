//! One desktop per edition and user session, including startup handoff.
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::Arc;
#[cfg(all(unix, test))]
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(windows)]
use vnt_host::windows::native::{wide, Handle};
#[cfg(windows)]
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{GetLastError, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject},
    },
};

pub struct Instance {
    #[cfg(windows)]
    _mutex: Handle,
    #[cfg(windows)]
    show: Arc<Handle>,
    #[cfg(unix)]
    listener: UnixListener,
    #[cfg(unix)]
    path: PathBuf,
}

impl Instance {
    pub fn acquire(installed: bool) -> anyhow::Result<Option<Self>> {
        Self::named(if installed { "installed" } else { "portable" })
    }

    #[cfg(windows)]
    fn named(edition: &str) -> anyhow::Result<Option<Self>> {
        let name = format!(r"Local\VntRemote.Desktop.{edition}");
        unsafe {
            let show = Handle(CreateEventW(
                None,
                false,
                false,
                PCWSTR(wide(format!("{name}.Show")).as_ptr()),
            )?);
            let mutex = Handle(CreateMutexW(None, false, PCWSTR(wide(name).as_ptr()))?);
            if GetLastError() == ERROR_ALREADY_EXISTS {
                SetEvent(show.0)?;
                return Ok(None);
            }
            Ok(Some(Self {
                _mutex: mutex,
                show: Arc::new(show),
            }))
        }
    }

    #[cfg(unix)]
    fn named(edition: &str) -> anyhow::Result<Option<Self>> {
        let path = std::env::temp_dir().join(format!("vnt-remote-{edition}.sock"));
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                if UnixStream::connect(&path).is_ok() {
                    return Ok(None);
                }
                let _ = std::fs::remove_file(&path);
                UnixListener::bind(&path)?
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Some(Self { listener, path }))
    }

    pub fn listen(&self, app: tauri::AppHandle) {
        #[cfg(windows)]
        {
            let show = self.show.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    if unsafe { WaitForSingleObject(show.0, 0) } == WAIT_OBJECT_0 {
                        crate::tray::show_main_window(&app);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            });
        }
        #[cfg(unix)]
        {
            let listener = match self.listener.try_clone() {
                Ok(listener) => listener,
                Err(error) => {
                    tracing::warn!(%error, "无法复制单实例监听器");
                    return;
                }
            };
            if let Err(error) = listener.set_nonblocking(true) {
                tracing::warn!(%error, "无法设置单实例监听器");
                return;
            }
            tauri::async_runtime::spawn(async move {
                let listener = match tokio::net::UnixListener::from_std(listener) {
                    Ok(listener) => listener,
                    Err(error) => {
                        tracing::warn!(%error, "无法接管单实例监听器");
                        return;
                    }
                };
                loop {
                    match listener.accept().await {
                        Ok(_) => crate::tray::show_main_window(&app),
                        Err(error) => {
                            tracing::debug!(%error, "单实例监听器已停止");
                            break;
                        }
                    }
                }
            });
        }
    }
}

#[cfg(unix)]
impl Drop for Instance {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn duplicate_launch_notifies_owner_and_exit_allows_relaunch() {
        let name = format!("test.{}", vnt_host::windows::native::random().unwrap());
        let first = Instance::named(&name).unwrap().unwrap();
        assert!(Instance::named(&name).unwrap().is_none());
        assert_eq!(
            unsafe { WaitForSingleObject(first.show.0, 0) },
            WAIT_OBJECT_0
        );
        drop(first);
        assert!(Instance::named(&name).unwrap().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn editions_can_run_together() {
        let name = vnt_host::windows::native::random().unwrap();
        let installed = Instance::named(&format!("{name}.installed"))
            .unwrap()
            .unwrap();
        let portable = Instance::named(&format!("{name}.portable"))
            .unwrap()
            .unwrap();
        assert!(Instance::named(&format!("{name}.installed"))
            .unwrap()
            .is_none());
        assert!(Instance::named(&format!("{name}.portable"))
            .unwrap()
            .is_none());
        drop((installed, portable));
    }

    #[cfg(windows)]
    #[test]
    fn second_process_restores_existing_instance() {
        const TEST_NAME: &str = "VNT_INSTANCE_TEST_NAME";
        if let Ok(name) = std::env::var(TEST_NAME) {
            assert!(Instance::named(&name).unwrap().is_none());
            return;
        }
        let name = format!("test.{}", vnt_host::windows::native::random().unwrap());
        let first = Instance::named(&name).unwrap().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "instance::tests::second_process_restores_existing_instance",
                "--nocapture",
            ])
            .env(TEST_NAME, name)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(
            unsafe { WaitForSingleObject(first.show.0, 0) },
            WAIT_OBJECT_0
        );
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_launch_is_rejected_and_relaunch_allows() {
        let edition = format!(
            "test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let first = Instance::named(&edition).unwrap().unwrap();
        assert!(Instance::named(&edition).unwrap().is_none());
        drop(first);
        assert!(Instance::named(&edition).unwrap().is_some());
    }
}
