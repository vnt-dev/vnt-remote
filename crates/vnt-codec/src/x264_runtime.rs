use super::EncodeError;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const DLL: &str = "libx264-165.dll";
const ARCHIVE_PATH: &str = "ucrt64/bin/libx264-165.dll";
const MAX_DLL_BYTES: usize = 4 * 1024 * 1024;
static INSTALL: Mutex<()> = Mutex::new(());

#[derive(Deserialize)]
struct Runtime<'a> {
    version: &'a str,
    url: &'a str,
    archive_sha256: &'a str,
    dll_sha256: &'a str,
}

pub(super) fn worker_path() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    if !cfg!(target_arch = "x86_64") {
        return None;
    }
    worker_path_for(&executable)
}

fn worker_path_for(executable: &Path) -> Option<PathBuf> {
    const WORKER: &str = "vnt-x264-worker.exe";
    let adjacent = executable.with_file_name(WORKER);
    if adjacent.is_file() {
        return Some(adjacent);
    }

    let profile = executable.ancestors().find(|directory| {
        directory
            .file_name()
            .is_some_and(|name| name == "debug" || name == "release")
    })?;
    [profile.join(WORKER), profile.join("deps").join(WORKER)]
        .into_iter()
        .find(|candidate| candidate.is_file())
}

pub(super) fn ensure() -> Result<PathBuf, EncodeError> {
    let runtime: Runtime<'_> =
        serde_json::from_str(include_str!("../../../tools/x264-worker/runtime.json"))
            .expect("valid pinned x264 runtime manifest");
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| EncodeError::Create("找不到被控端的本地应用数据目录".into()))?;
    let directory = root.join("VntRemote").join("codecs").join(runtime.version);
    let destination = directory.join(DLL);
    let _install = INSTALL.lock().unwrap_or_else(|error| error.into_inner());
    if !valid_dll(&destination, &runtime) {
        install(&directory, &destination, &runtime)
            .map_err(|error| EncodeError::Create(format!("下载或安装 x264 运行库失败：{error}")))?;
    }
    Ok(destination)
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn valid_dll(path: &Path, runtime: &Runtime<'_>) -> bool {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| {
            file.take((MAX_DLL_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
        })
        .is_ok_and(|size| size <= MAX_DLL_BYTES && sha256(&bytes) == runtime.dll_sha256)
}

fn download(curl: &Path, url: &str, checksum: &str) -> io::Result<Vec<u8>> {
    let output = Command::new(curl)
        .creation_flags(CREATE_NO_WINDOW.0)
        .args([
            "--disable",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "3",
            "--max-time",
            "6",
            "--max-filesize",
            "1048576",
            url,
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    if sha256(&output.stdout) != checksum {
        return Err(io::Error::other("x264 下载包校验失败"));
    }
    Ok(output.stdout)
}

fn install(directory: &Path, destination: &Path, runtime: &Runtime<'_>) -> io::Result<()> {
    log::info!("开始下载 x264 运行库 {}", runtime.version);
    let system = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("找不到 Windows 系统目录"))?;
    let curl = system.join("System32/curl.exe");
    let package = runtime
        .url
        .strip_prefix("https://mirror.msys2.org/")
        .expect("pinned MSYS2 archive URL");
    let preferred = format!("https://mirrors.tuna.tsinghua.edu.cn/msys2/{package}");
    let archive = download(&curl, &preferred, runtime.archive_sha256).or_else(|error| {
        log::warn!("x264 镜像下载失败，改用 MSYS2 自动选源：{error}");
        download(&curl, runtime.url, runtime.archive_sha256)
    })?;
    let decoder =
        ruzstd::decoding::StreamingDecoder::new(archive.as_slice()).map_err(io::Error::other)?;
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries()? {
        let entry = entry?;
        if entry.header().entry_type().is_file() && entry.path()? == Path::new(ARCHIVE_PATH) {
            let mut dll = Vec::new();
            entry
                .take((MAX_DLL_BYTES + 1) as u64)
                .read_to_end(&mut dll)?;
            if dll.len() > MAX_DLL_BYTES || sha256(&dll) != runtime.dll_sha256 {
                return Err(io::Error::other("x264 运行库校验失败"));
            }
            fs::create_dir_all(directory)?;
            let mut staged = tempfile::NamedTempFile::new_in(directory)?;
            staged.write_all(&dll)?;
            staged.as_file().sync_all()?;
            if let Err(error) = staged.persist(destination) {
                if !valid_dll(destination, runtime) {
                    return Err(error.error);
                }
            }
            log::info!("x264 运行库 {} 已就绪", runtime.version);
            return Ok(());
        }
    }
    Err(io::Error::other("x264 下载包缺少运行库"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_out_dir_test_binary_finds_worker_in_profile_deps() {
        let directory = tempfile::tempdir().unwrap();
        let test_binary_dir = directory
            .path()
            .join("target/debug/build/vnt-codec/fingerprint/out");
        let worker_dir = directory.path().join("target/debug/deps");
        fs::create_dir_all(&test_binary_dir).unwrap();
        fs::create_dir_all(&worker_dir).unwrap();
        let executable = test_binary_dir.join("vnt-codec-test.exe");
        let worker = worker_dir.join("vnt-x264-worker.exe");
        fs::write(&executable, []).unwrap();
        fs::write(&worker, []).unwrap();

        assert_eq!(worker_path_for(&executable), Some(worker));
    }

    #[test]
    fn packaged_worker_adjacent_to_executable_takes_precedence() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("vnt-service.exe");
        let worker = directory.path().join("vnt-x264-worker.exe");
        fs::write(&executable, []).unwrap();
        fs::write(&worker, []).unwrap();

        assert_eq!(worker_path_for(&executable), Some(worker));
    }
}
