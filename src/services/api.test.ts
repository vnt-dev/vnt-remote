import { afterEach, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { api, type ConnectionParams } from './api';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
afterEach(() => {
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

const connection: ConnectionParams = {
  host: '127.0.0.1',
  port: 29875,
  password: 'test',
  codecs: ['hevc', 'h264'],
  fps: 30,
  bitrateKbps: 8000,
  transport: 'hybrid',
  resolutionMode: 'none',
  targetWidth: 0,
  targetHeight: 0,
  audioEnabled: false,
  audioDeviceId: null,
};

it('passes the selected device, video, and input options to the native window', async () => {
  const params: ConnectionParams = {
    ...connection,
    transport: 'vnt',
    serverConfigId: 'server',
    serverNodeId: 'peer',
    serverNetworkCode: 'group',
    hardwareCodecs: ['hevc'],
    encoderMode: 'software',
    colorDepth: 15,
    chromaSampling: '444',
    hdr: true,
    mouseMode: 'relative',
    clipboardEnabled: true,
    showWallpaper: true,
    dragFullWindows: false,
    fecEnabled: true,
    resolutionMode: 'scale',
    targetWidth: 1920,
    targetHeight: 1080,
    audioEnabled: true,
    audioDeviceId: 'headset-id',
  };
  await api.openControlWindow(params);
  expect(invoke).toHaveBeenCalledWith('open_control_window', { params });
});

it('snapshots clipboard preferences for each remote window', async () => {
  vi.stubGlobal('localStorage', { getItem: () => '0' });
  await api.openControlWindow(connection);
  expect(invoke).toHaveBeenLastCalledWith('open_control_window', {
    params: expect.objectContaining({ clipboardEnabled: false }),
  });
  await api.openControlWindow({ ...connection, clipboardEnabled: true });
  expect(invoke).toHaveBeenLastCalledWith('open_control_window', {
    params: expect.objectContaining({ clipboardEnabled: true }),
  });
});

it('lists audio endpoints through the native backend', async () => {
  const endpoints = [{ id: 'headset', name: '耳机', isDefault: true }];
  vi.mocked(invoke).mockResolvedValueOnce(endpoints);
  expect(await api.listAudioPlaybackDevices()).toEqual(endpoints);
  expect(invoke).toHaveBeenCalledWith('list_audio_playback_devices');
});
