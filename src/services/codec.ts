import { api, type EncoderMode } from './api';

export interface CodecSupport {
  h264: boolean;
  hevc: boolean;
  av1: boolean;
  hevc444?: boolean;
  hevcHdr?: boolean;
  hevcHdr444?: boolean;
}

export async function probeCodecSupport(): Promise<CodecSupport> {
  const capabilities = await api.videoCapabilities().catch(() => []);
  const supports = (codec: string) =>
    capabilities.some((c) => c.codec === codec && (c.hardware || c.software));
  const hevc = capabilities.find((c) => c.codec === 'hevc' && c.hardware);
  return {
    h264: supports('h264'),
    hevc: supports('hevc'),
    av1: supports('av1'),
    hevc444: hevc?.hevc444 === true,
    hevcHdr: hevc?.hevcHdr === true,
    hevcHdr444: hevc?.hevcHdr444 === true,
  };
}
export async function supportedCodecList(): Promise<string[]> {
  const supported = await probeCodecSupport();
  return (['av1', 'hevc', 'h264'] as const).filter((codec) => supported[codec]);
}
export async function supportedHardwareCodecList(codecs: string[]): Promise<string[]> {
  if (!loadHwDecodePref()) return [];
  const caps = await api.videoCapabilities();
  return codecs.filter((codec) => caps.some((c) => c.codec === codec && c.hardware));
}
const HW_DECODE_KEY = 'vnt.hwDecode';
export function loadHwDecodePref(): boolean {
  try {
    return localStorage.getItem(HW_DECODE_KEY) !== '0';
  } catch {
    return true;
  }
}
export function saveHwDecodePref(on: boolean) {
  try {
    localStorage.setItem(HW_DECODE_KEY, on ? '1' : '0');
  } catch {
    /* preference is session-only */
  }
}

// Each switch evaluates the complete target format, not two partial probes.
export function videoFormatAvailability(
  caps: CodecSupport,
  hardware: boolean,
  codec: string,
  hdr: boolean,
  chroma: string,
  encoderMode: EncoderMode = 'auto',
) {
  if (encoderMode === 'software') {
    return { chroma444: false, hdr: false, reason: '仅软件编码使用 SDR 4:2:0' };
  }
  const allowed = hardware && (codec === 'auto' || codec === 'hevc');
  return {
    chroma444: allowed && (hdr ? caps.hevcHdr444 === true : caps.hevc444 === true),
    hdr: allowed && (chroma === '444' ? caps.hevcHdr444 === true : caps.hevcHdr === true),
    reason: !hardware
      ? '需开启硬件解码'
      : !allowed
        ? '需选择 H.265 或自动协商'
        : '按本机硬件能力启用；连接时检查对端能力',
  };
}
