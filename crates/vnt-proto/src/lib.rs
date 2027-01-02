//! vnt-remote 线路协议。
//!
//! - TCP 控制通道：`[u8 msg_type][u32 BE len][protobuf payload]`，见 [`control`]
//! - UDP 视频通道：定长 15 字节分片头 + 数据，见 [`udp`]
//! - 编解码协商：见 [`negotiate`]

pub mod audio;
pub mod auth;
pub mod clipboard;
pub mod color_depth;
pub mod control;
pub mod cursor;
pub mod input;
pub mod negotiate;
pub mod recovery;
pub mod screen;
pub mod session;
pub mod system;
pub mod timing;
pub mod transport;
pub mod udp;
pub mod validation;

/// Input sequencing and datagram movement; both peers must use this version.
pub const PROTO_VER: u32 = 5;

/// 默认端口（TCP 与 UDP 各监听一份）。
pub const DEFAULT_PORT: u16 = 29875;

/// 视频编码器类型（与 proto 的 `Codec` 对应，Rust 侧常用形式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::Av1 => "av1",
        }
    }

    pub fn from_proto(c: pb::Codec) -> Option<Self> {
        match c {
            pb::Codec::H264 => Some(Codec::H264),
            pb::Codec::Hevc => Some(Codec::Hevc),
            pb::Codec::Av1 => Some(Codec::Av1),
            pb::Codec::Unspecified => None,
        }
    }

    pub fn to_proto(self) -> pb::Codec {
        match self {
            Codec::H264 => pb::Codec::H264,
            Codec::Hevc => pb::Codec::Hevc,
            Codec::Av1 => pb::Codec::Av1,
        }
    }

    /// WebCodecs 解码探测用的 codec 字符串（不带级别，探测时足够）。
    pub fn webcodec_string(self) -> &'static str {
        match self {
            Codec::H264 => "avc1.640028",
            Codec::Hevc => "hev1.1.6.L120.90",
            Codec::Av1 => "av01.0.08M.08",
        }
    }
}

/// prost 生成的 protobuf 类型。
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/vnt.rs"));
}

/// Per-connection network transport shared by IPC and handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Hybrid,
    Tcp,
    Vnt,
    Quic,
}
impl Transport {
    pub fn to_proto(self) -> pb::Transport {
        match self {
            Self::Hybrid => pb::Transport::Hybrid,
            Self::Tcp => pb::Transport::Tcp,
            Self::Vnt => pb::Transport::Vnt,
            Self::Quic => pb::Transport::Quic,
        }
    }
    pub fn from_wire(value: i32) -> Result<Self, &'static str> {
        match pb::Transport::try_from(value) {
            Ok(pb::Transport::Hybrid) => Ok(Self::Hybrid),
            Ok(pb::Transport::Tcp) => Ok(Self::Tcp),
            Ok(pb::Transport::Vnt) => Ok(Self::Vnt),
            Ok(pb::Transport::Quic) => Ok(Self::Quic),
            _ => Err("未知通信协议"),
        }
    }
}

/// Negotiated platform capabilities (protocol v1).
pub const CAP_TEXT: u32 = 1;
pub const CAP_IMAGE: u32 = 2;
pub const CAP_FILES: u32 = 4;
pub const CAP_RESOLUTION: u32 = 8;
pub const CAP_CURSOR: u32 = 16;
pub const CAP_VIRTUAL: u32 = 32;
pub const CAP_EXCLUSIVE: u32 = 64;
/// A screen-scoped paste command can carry a file offer instead of text.
pub const CAP_FILE_PASTE: u32 = 128;

impl pb::VirtualDisplay {
    pub fn normalized(&self) -> Result<Self, String> {
        let mut spec = self.clone();
        if !matches!(spec.mode.as_str(), "off" | "auto" | "extend" | "exclusive") {
            return Err("无效的虚拟屏模式".into());
        }
        if (spec.width, spec.height) == (0, 0) {
            (spec.width, spec.height) = (1920, 1080);
        }
        if spec.hz == 0 {
            spec.hz = 60;
        }
        if !matches!(spec.hz, 60 | 90 | 120 | 144)
            || ![spec.width, spec.height]
                .into_iter()
                .all(|n| (240..=8192).contains(&n) && n % 2 == 0)
            || spec.width * spec.height > 33_177_600
        {
            return Err("虚拟屏尺寸或刷新率无效".into());
        }
        Ok(spec)
    }
}

/// Region-video capability bits shared by Hello/Welcome/ScreenInfo/StreamReset.
// Keep the stable uulan capability numbers on the wire; bits 6..8 are reserved
// for layouts that were never released.
pub const VIDEO_CAP_REGIONS: u32 = 8;
pub const VIDEO_CAP_TIERS: u32 = 16;
pub const VIDEO_CAP_DUAL_ATLAS: u32 = 32;
pub const VIDEO_CAP_444: u32 = 1 << 9;
pub const VIDEO_CAP_HDR: u32 = 1 << 11;
pub const VIDEO_CAP_UHR3: u32 = VIDEO_CAP_DUAL_ATLAS;
pub const VIDEO_CAP_ALL_SDR: u32 =
    VIDEO_CAP_REGIONS | VIDEO_CAP_TIERS | VIDEO_CAP_DUAL_ATLAS | VIDEO_CAP_444;
pub fn platform_capabilities() -> u32 {
    CAP_TEXT
        | CAP_CURSOR
        | if cfg!(target_os = "linux") {
            0
        } else {
            CAP_IMAGE
        }
        | if cfg!(any(windows, target_os = "macos")) {
            CAP_FILES | CAP_FILE_PASTE
        } else {
            0
        }
        | if cfg!(windows) { CAP_RESOLUTION } else { 0 }
}

/// Platform-independent application notifications. Never include credentials.
pub trait EventSink: Send + Sync + 'static {
    fn emit_json(&self, event: &str, payload_json: String);
}
pub struct NoopEventSink;
impl EventSink for NoopEventSink {
    fn emit_json(&self, _: &str, _: String) {}
}
