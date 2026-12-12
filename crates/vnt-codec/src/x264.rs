//! Independent Windows H.264 encoder connected by ordinary media pipes.

use crate::{
    EncodeError, EncodeParams, EncodedPacket, QualityTier, ReconfigureResult, VideoEncoder,
};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use vnt_proto::Codec;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

#[path = "x264_runtime.rs"]
mod runtime;

const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PACKET_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn installable() -> bool {
    runtime::worker_path().is_some()
}

/// Called after authentication and format selection, before sending Welcome.
pub fn prepare() -> Result<(), EncodeError> {
    if !installable() {
        return Err(EncodeError::Create("缺少独立的 x264 编码进程".into()));
    }
    runtime::ensure().map(|_| ())
}

struct Frame {
    pixels: Vec<u8>,
    force_idr: bool,
}

struct Process {
    child: Child,
    requests: Option<Sender<Frame>>,
    responses: Receiver<io::Result<(Vec<u8>, Vec<u8>)>>,
    io_thread: Option<JoinHandle<()>>,
}

impl Process {
    fn open(executable: &Path, dll: &Path, p: &EncodeParams) -> Result<Self, EncodeError> {
        let peak = if p.peak_bitrate_kbps == 0 {
            (p.bitrate_kbps * 2).min(500_000)
        } else {
            p.peak_bitrate_kbps
        };
        let mut child = Command::new(executable)
            .arg(dll)
            .args(
                [
                    p.width,
                    p.height,
                    p.fps,
                    p.bitrate_kbps,
                    peak,
                    p.gop.clamp(1, i32::MAX as u32),
                ]
                .map(|value| value.to_string()),
            )
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| EncodeError::Create(format!("启动 x264 进程失败：{error}")))?;
        let mut input = child.stdin.take().expect("piped x264 stdin");
        let mut output = BufReader::new(child.stdout.take().expect("piped x264 stdout"));
        let header = format!(
            "YUV4MPEG2 W{} H{} F{}:1 Ip A1:1 C420\n",
            p.width, p.height, p.fps
        );
        let (started, ready) = mpsc::channel();
        let (requests, frames) = mpsc::channel::<Frame>();
        let (packets, responses) = mpsc::channel();
        let mut process = Self {
            child,
            requests: Some(requests),
            responses,
            io_thread: None,
        };
        let io_thread = thread::Builder::new()
            .name("vnt-x264-pipes".into())
            .spawn(move || {
                let start = input
                    .write_all(header.as_bytes())
                    .and_then(|()| expect_line(&mut output, "X264 READY\r\n"));
                let running = start.is_ok();
                if started.send(start).is_err() || !running {
                    return;
                }
                for frame in frames {
                    let marker = if frame.force_idr {
                        b"FRAME XIDR=1\n".as_slice()
                    } else {
                        b"FRAME\n"
                    };
                    let result = input
                        .write_all(marker)
                        .and_then(|()| input.write_all(&frame.pixels))
                        .and_then(|()| read_packet(&mut output))
                        .map(|packet| (frame.pixels, packet));
                    let running = result.is_ok();
                    if packets.send(result).is_err() || !running {
                        break;
                    }
                }
            })
            .map_err(|error| EncodeError::Create(format!("启动 x264 管道线程失败：{error}")))?;
        process.io_thread = Some(io_thread);
        ready
            .recv_timeout(EXCHANGE_TIMEOUT)
            .map_err(|error| EncodeError::Create(format!("x264 进程未就绪：{error}")))?
            .map_err(|error| EncodeError::Create(format!("x264 初始化失败：{error}")))?;
        Ok(process)
    }

    fn encode(&mut self, frame: Frame) -> Result<(Vec<u8>, Vec<u8>), EncodeError> {
        self.requests
            .as_ref()
            .expect("active x264 process")
            .send(frame)
            .map_err(|_| EncodeError::Encode("x264 进程已退出".into()))?;
        self.responses
            .recv_timeout(EXCHANGE_TIMEOUT)
            .map_err(|error| EncodeError::Encode(format!("等待 x264 出帧失败：{error}")))?
            .map_err(|error| EncodeError::Encode(format!("x264 管道错误：{error}")))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.requests.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(thread) = self.io_thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_line(input: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    input.take(128).read_line(&mut line)?;
    Ok(line)
}

fn expect_line(input: &mut impl BufRead, expected: &str) -> io::Result<()> {
    if read_line(input)? == expected {
        Ok(())
    } else {
        Err(io::Error::other("x264 输出头不完整或格式错误"))
    }
}

fn read_packet(input: &mut impl BufRead) -> io::Result<Vec<u8>> {
    expect_line(input, "--frame\r\n")?;
    expect_line(input, "Content-Type: video/H264\r\n")?;
    let length = read_line(input)?;
    let size = length
        .strip_prefix("Content-Length: ")
        .and_then(|value| value.strip_suffix("\r\n"))
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|size| (1..=MAX_PACKET_BYTES).contains(size))
        .ok_or_else(|| io::Error::other("x264 编码帧长度无效"))?;
    expect_line(input, "\r\n")?;
    let mut data = vec![0; size];
    input.read_exact(&mut data)?;
    expect_line(input, "\r\n")?;
    Ok(data)
}

pub(crate) struct X264Encoder {
    executable: PathBuf,
    dll: PathBuf,
    process: Option<Process>,
    params: Option<EncodeParams>,
    i420: Vec<u8>,
    force_idr: bool,
}

impl X264Encoder {
    pub(crate) fn new() -> Result<Self, EncodeError> {
        let executable = runtime::worker_path()
            .ok_or_else(|| EncodeError::Create("缺少独立的 x264 编码进程".into()))?;
        Ok(Self {
            executable,
            dll: runtime::ensure()?,
            process: None,
            params: None,
            i420: Vec::new(),
            force_idr: false,
        })
    }
}

impl VideoEncoder for X264Encoder {
    fn codec(&self) -> Codec {
        Codec::H264
    }
    fn is_hardware(&self) -> bool {
        false
    }
    fn name(&self) -> &str {
        "x264"
    }
    fn is_variable_bitrate(&self) -> bool {
        true
    }

    fn configure(&mut self, p: &EncodeParams) -> Result<(), EncodeError> {
        p.validate()?;
        if p.full_chroma || p.hdr {
            return Err(EncodeError::Unsupported);
        }
        if self.process.is_some() && self.params == Some(*p) {
            return Ok(());
        }
        let process = Process::open(&self.executable, &self.dll, p)?;
        self.process = Some(process);
        self.params = Some(*p);
        self.i420
            .resize(p.width as usize * p.height as usize * 3 / 2, 0);
        self.force_idr = false;
        Ok(())
    }

    fn reconfigure(
        &mut self,
        p: &EncodeParams,
        _: QualityTier,
    ) -> Result<ReconfigureResult, EncodeError> {
        if self.process.is_some() && self.params == Some(*p) {
            return Ok(ReconfigureResult::Unchanged);
        }
        self.configure(p)?;
        Ok(ReconfigureResult::Rebuilt {
            quality_applied: false,
        })
    }

    fn encode(
        &mut self,
        bgra: &[u8],
        pts_ms: u64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<(), EncodeError> {
        let p = self
            .params
            .ok_or_else(|| EncodeError::Encode("x264 尚未配置".into()))?;
        let process = self
            .process
            .as_mut()
            .ok_or_else(|| EncodeError::Encode("x264 尚未启动".into()))?;
        let (width, height) = (p.width as usize, p.height as usize);
        if bgra.len() != width * height * 4 {
            return Err(EncodeError::Encode("x264 BGRA 帧尺寸不符".into()));
        }
        crate::color::bgra_to_i420(bgra, width, height, &mut self.i420);
        let frame = Frame {
            pixels: std::mem::take(&mut self.i420),
            force_idr: self.force_idr,
        };
        let (pixels, data) = match process.encode(frame) {
            Ok(packet) => packet,
            Err(error) => {
                self.process = None;
                return Err(error);
            }
        };
        self.i420 = pixels;
        self.force_idr = false;
        let keyframe = data
            .windows(4)
            .any(|nal| nal[..3] == [0, 0, 1] && nal[3] & 31 == 5);
        out.push(EncodedPacket {
            encode_end_us: None,
            keyframe,
            pts_ms,
            data,
        });
        Ok(())
    }

    fn force_keyframe(&mut self) -> Result<(), EncodeError> {
        self.force_idr = true;
        Ok(())
    }
}
