import { afterEach, describe, expect, it, vi } from 'vitest';
import { api } from './api';
import { probeCodecSupport, supportedHardwareCodecList, videoFormatAvailability } from './codec';
vi.mock('./api', () => ({ api: { videoCapabilities: vi.fn() } }));
afterEach(() => vi.unstubAllGlobals());
describe('native decoder negotiation', () => {
  it('advertises actual hardware and software capabilities separately', async () => {
    vi.mocked(api.videoCapabilities).mockResolvedValue([
      { codec: 'h264', hardware: true, software: true },
      { codec: 'hevc', hardware: false, software: true },
      { codec: 'av1', hardware: false, software: false },
    ]);
    expect(await probeCodecSupport()).toEqual({
      h264: true,
      hevc: true,
      av1: false,
      hevc444: false,
      hevcHdr: false,
      hevcHdr444: false,
    });
    expect(await supportedHardwareCodecList(['h264', 'hevc', 'av1'])).toEqual(['h264']);
  });
  it('preserves the hardware-decoding preference', async () => {
    vi.stubGlobal('localStorage', { getItem: () => '0' });
    expect(await supportedHardwareCodecList(['h264'])).toEqual([]);
  });
});

it('enables the full HDR444 combination only after its own hardware probe', () => {
  const caps = {
    h264: true,
    hevc: true,
    av1: false,
    hevc444: true,
    hevcHdr: true,
    hevcHdr444: false,
  };
  expect(videoFormatAvailability(caps, true, 'auto', true, '444')).toMatchObject({
    chroma444: false,
    hdr: false,
  });
  expect(videoFormatAvailability(caps, true, 'hevc', false, '420')).toMatchObject({
    chroma444: true,
    hdr: true,
  });
  caps.hevcHdr444 = true;
  expect(videoFormatAvailability(caps, true, 'hevc', true, '444')).toMatchObject({
    chroma444: true,
    hdr: true,
  });
  expect(videoFormatAvailability(caps, true, 'hevc', true, '444', 'software')).toMatchObject({
    chroma444: false,
    hdr: false,
  });
  for (const [hardware, codec] of [
    [false, 'auto'],
    [true, 'h264'],
    [true, 'av1'],
  ] as const)
    expect(videoFormatAvailability(caps, hardware, codec, true, '444')).toMatchObject({
      chroma444: false,
      hdr: false,
    });
});
