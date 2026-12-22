// Tauri invoke 封装与类型定义
import { invoke } from '@tauri-apps/api/core';
import {
  loadClipboardSyncPref,
  loadColorDepthPref,
  loadChromaSamplingPref,
  loadHdrPref,
  type ColorDepth,
} from './prefs';

export type Transport = 'hybrid' | 'tcp' | 'quic' | 'vnt';
export type ResolutionMode = 'none' | 'scale' | 'change';
export type EncoderMode = 'auto' | 'hardware' | 'software';

export interface LinkConfig {
  id: string;
  name: string;
  deviceName: string;
  enabled: boolean;
  mode: string;
  subscription: string;
  servers: string[];
  networkCode: string;
  connectionId: string;
  encryptionPassword: string;
}
export interface OnlineDevice {
  id: string;
  name: string;
  connectionId: string;
  direct: boolean;
}
export interface LinkStatus {
  phase: string;
  error: string | null;
  networkCode: string;
  deviceId: string;
  localConnectionId: string;
  devices: OnlineDevice[];
}
export interface ProfileStatus extends LinkStatus {
  configId: string;
  name: string;
  enabled: boolean;
}
export interface AppConfig {
  servers: LinkConfig[];
  passwordAction?: 'keep' | 'set' | 'clear';
  formatVersion: 1;
  selectedTargets: CaptureTarget[];
  password: string;
  passwordConfigured: boolean;
  port: number;
  screenRegions: ScreenRegion[];
  clipboard: boolean;
  audio: boolean;
  hardwareEncode: boolean;
  /** 允许主控端操作本机，默认开启。 */
  allowControl: boolean;
  captureBorder: boolean;
}

export type CaptureTarget = { kind: 'monitor'; name: string } | { kind: 'region'; id: string };
export interface ScreenRegion {
  id: string;
  name: string;
  monitorName: string;
  screenWidth: number;
  screenHeight: number;
  orientation: number;
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface MonitorInfo {
  orientation: number;
  index: number;
  width: number;
  height: number;
  name: string;
  hmonitor: number;
  primary: boolean;
}

export interface AudioPlaybackDevice {
  id: string;
  name: string;
  isDefault: boolean;
}

export interface ServerStatus {
  /** Windows 服务生命周期；state / running 表示被控实例。 */
  serviceState?: string;
  installed: boolean;
  monitors: MonitorInfo[];
  state: string;
  autoStart: boolean;
  passwordConfigured: boolean;
  consoleSession: number | null;
  desktop: string;
  error: string | null;
  running: boolean;
  port: number;
  sessions: ServerSessionInfo[];
}

export interface AgentSkillStatus {
  installed: boolean;
  directory: string;
}

export interface ServerSessionInfo {
  audioEnabled: boolean;
  transport: Transport;
  sessionId: number;
  peer: string;
  codec: string;
  hardware: boolean;
  encoderName: string;
  width: number;
  height: number;
  /** 仅共享屏幕（观看模式）会话。 */
  viewOnly: boolean;
}

export type OperatingSystem = 'windows' | 'macos' | 'linux' | 'android' | 'ios' | 'other';

export type TransferDirection = 'send' | 'receive';
/** 传输状态：进行中 / 完成 / 失败 / 已取消。 */
export type TransferState = 'active' | 'done' | 'failed' | 'cancelled';

/** Rust `clipboard://transfer` 事件负载。 */
export interface ClipboardFileOffer {
  offerId: number;
  name: string;
  fileCount: number;
  totalBytes: number;
}

export interface ClipboardTransfer {
  connectionId: string;
  sessionId: number;
  transferId: number;
  direction: TransferDirection;
  state: TransferState;
  /** 当前文件名（多文件时为正在传输的那个）或顶层条目名。 */
  name: string;
  fileIndex: number;
  fileCount: number;
  completedBytes: number;
  totalBytes: number;
  speedKbps: number;
  reason?: string;
}

export interface ConnectionParams {
  encoderMode?: EncoderMode;
  chromaSampling?: '420' | '444';
  hdr?: boolean;
  mouseMode?: 'absolute' | 'relative';
  clipboardEnabled?: boolean;
  serverConfigId?: string;
  serverNodeId?: string;
  serverNetworkCode?: string;
  colorDepth?: ColorDepth;
  showWallpaper?: boolean;
  dragFullWindows?: boolean;
  fecEnabled?: boolean;
  resolutionMode: ResolutionMode;
  targetWidth: number;
  targetHeight: number;
  audioEnabled: boolean;
  audioDeviceId: string | null;
  transport: Transport;
  host: string;
  port: number;
  password: string;
  codecs: string[];
  hardwareCodecs?: string[];
  fps: number;
  bitrateKbps: number;
}
interface DecoderCapability {
  codec: string;
  hardware: boolean;
  software: boolean;
  hevc444?: boolean;
  hevcHdr?: boolean;
  hevcHdr444?: boolean;
}

export interface PlatformInfo {
  platform: 'windows' | 'macos';
  fileClipboard: boolean;
  physicalResolution: boolean;
  screenRecording: boolean;
  accessibility: boolean;
}
export const api = {
  videoCapabilities: () => invoke<DecoderCapability[]>('video_capabilities'),
  platformInfo: () => invoke<PlatformInfo>('platform_info'),
  requestPlatformPermission: (permission: 'screenRecording' | 'accessibility', settings = false) =>
    invoke<void>('request_platform_permission', { permission, settings }),
  pickScreenRegion: () => invoke<ScreenRegion | null>('pick_screen_region'),
  appEdition: () => invoke<'installed' | 'portable'>('app_edition'),
  agentSkillStatus: () => invoke<AgentSkillStatus>('agent_skill_status'),
  setAgentSkillInstalled: (enabled: boolean) =>
    invoke<AgentSkillStatus>('set_agent_skill_installed', { enabled }),
  computerName: () => invoke<string>('computer_name'),
  desktopUpdateHandoff: (preparing: boolean) =>
    invoke<void>('desktop_update_handoff', { preparing }),
  openReleasePage: () => invoke<void>('open_release_page'),
  getConfig: () => invoke<AppConfig>('get_config'),
  setConfig: (config: AppConfig) => invoke<void>('set_config', { config }),
  serverLinkStatus: () => invoke<ProfileStatus[]>('server_link_status'),
  serverLinkApply: (config: LinkConfig) => invoke<void>('server_link_apply', { config }),
  serverLinkRemove: (configId: string) => invoke<void>('server_link_remove', { configId }),
  serverStart: () => invoke<void>('server_start'),
  serverStop: () => invoke<void>('server_stop'),
  serverStatus: () => invoke<ServerStatus>('server_status'),
  serverSetAutoStart: (enabled: boolean) => invoke<void>('server_set_auto_start', { enabled }),
  currentScreenSize: () => invoke<import('./resolution').ScreenSize | null>('current_screen_size'),
  listMonitors: () => invoke<MonitorInfo[]>('list_monitors'),
  listAudioPlaybackDevices: () => invoke<AudioPlaybackDevice[]>('list_audio_playback_devices'),
  /** 本机局域网出口地址（无法确定时返回错误，前端降级为仅显示端口）。 */
  localIp: () => invoke<string>('local_ip'),
  openControlWindow: (params: ConnectionParams) =>
    invoke<string>('open_control_window', {
      params: {
        ...params,
        clipboardEnabled: params.clipboardEnabled ?? loadClipboardSyncPref(),
        colorDepth: params.colorDepth ?? loadColorDepthPref(),
        chromaSampling: params.chromaSampling ?? loadChromaSamplingPref(),
        hdr: params.hdr ?? loadHdrPref(),
      },
    }),
  /** 取消一个剪贴板文件传输（进行中才有效）。 */
  clipboardHostFileOffers: () => invoke<[string, number][]>('clipboard_host_file_offers'),
  clipboardFileOffer: (connectionId: string) =>
    invoke<ClipboardFileOffer | null>('clipboard_file_offer', { connectionId }),
  clipboardSaveFiles: (connectionId: string, offerId: number) =>
    invoke<boolean>('clipboard_save_files', { connectionId, offerId }),
  clipboardCancelTransfer: (connectionId: string, transferId: number) =>
    invoke<void>('clipboard_cancel_transfer', { connectionId, transferId }),
  clientClipboardEnabled: (connectionId: string) =>
    invoke<boolean>('client_clipboard_enabled', { connectionId }),
  /** 本会话剪贴板同步开关（运行时，不持久化）。 */
  clientSetClipboardEnabled: (connectionId: string, enabled: boolean) =>
    invoke<void>('client_set_clipboard_enabled', { connectionId, enabled }),
};
