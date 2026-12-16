import { execFileSync } from 'node:child_process';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { appendDownloadTable, findAndroidRelease } from './release-notes.mjs';

vi.mock('node:child_process', () => ({ execFileSync: vi.fn() }));

const source = {
  repository: 'vnt-dev/vnt-remote',
  tag: 'v0.1.0',
  androidRepository: 'vnt-dev/vnt-remote-app',
};
const desktopBase = 'https://github.com/vnt-dev/vnt-remote/releases/download/v0.1.0/';
const androidBase = 'https://github.com/vnt-dev/vnt-remote-app/releases/download/v0.1.0/';
const desktop = {
  body: '版本说明',
  assets: [
    { name: 'vnt-remote-0.1.0-windows-x64-setup.exe' },
    { name: 'vnt-remote-0.1.0-windows-x64-update.exe' },
    { name: 'VNT-windows-x64-portable.zip' },
    { name: 'VNT-macos-arm64-portable.app.zip' },
  ],
};
const android = {
  draft: false,
  published_at: '2026-11-01T00:00:00Z',
  assets: ['arm64-v8a', 'x86_64'].map((arch) => ({
    name: `VNTRemote-${arch}-release.apk`,
  })),
};

describe('release download table', () => {
  it('includes published APKs and ignores other Android assets', () => {
    const body = appendDownloadTable(
      desktop,
      {
        ...android,
        assets: [
          ...android.assets,
          { name: 'VNTRemote-universal-release.apk' },
          { name: 'VNTRemote-arm64-v8a-debug.apk' },
          { name: 'SHA256SUMS' },
        ],
      },
      source,
    );
    expect(body).toContain('| Windows | x64 | 安装版 |');
    expect(body).toContain(desktopBase + 'vnt-remote-0.1.0-windows-x64-setup.exe');
    expect(body).not.toContain('windows-x64-update.exe');
    expect(body).toContain('| macOS 14+ | Apple Silicon (arm64) |');
    for (const asset of android.assets) expect(body).toContain(androidBase + asset.name);
    expect(body).not.toContain('universal-release.apk');
    expect(body).not.toContain('debug.apk');
    expect(body).not.toContain('SHA256SUMS');
  });

  it.each([
    null,
    { ...android, draft: true },
    { ...android, published_at: null },
    { ...android, assets: [] },
  ])('keeps desktop links without a published Android APK: %j', (release) => {
    const body = appendDownloadTable(desktop, release, source);
    expect(body).toContain(desktopBase + 'vnt-remote-0.1.0-windows-x64-setup.exe');
    expect(body).not.toContain('| Android');
  });

  it('updates an existing table and preserves surrounding notes on reruns', () => {
    const initial = appendDownloadTable(desktop, null, source) + '\n## 使用说明\n保留后续说明\n';
    const body = appendDownloadTable({ ...desktop, body: initial }, android, source);
    expect(body.match(/## 系统版本与下载/g)).toHaveLength(1);
    expect(body).toContain(androidBase + 'VNTRemote-arm64-v8a-release.apk');
    expect(body).toContain('版本说明\n\n');
    expect(body).toContain('\n## 使用说明\n保留后续说明\n');
    expect(appendDownloadTable({ ...desktop, body }, android, source)).toBe(body);
  });

  it('adds a macOS DMG ahead of the portable ZIP when available', () => {
    const release = {
      ...desktop,
      body: appendDownloadTable(desktop, null, source),
      assets: [...desktop.assets, { name: 'vnt-remote-0.1.0-macos-arm64.dmg' }],
    };
    const body = appendDownloadTable(release, null, source);
    expect(body).toContain('| macOS 14+ | Apple Silicon (arm64) | DMG 安装版 |');
    expect(body.indexOf(desktopBase + 'vnt-remote-0.1.0-macos-arm64.dmg')).toBeLessThan(
      body.indexOf(desktopBase + 'VNT-macos-arm64-portable.app.zip'),
    );
  });

  it('uses the configured release tag even when the draft exposes temporary asset URLs', () => {
    const target = { ...source, repository: 'example/desktop', tag: 'v0.1.0-beta.1+build' };
    const draft = {
      ...desktop,
      assets: desktop.assets.map(({ name }) => ({
        name,
        url: `https://github.com/example/desktop/releases/download/untagged-abcdef/${name}`,
      })),
    };
    const body = appendDownloadTable(draft, android, target);
    expect(body).not.toContain('untagged-');
    expect(body).toContain(
      'https://github.com/example/desktop/releases/download/v0.1.0-beta.1%2Bbuild/vnt-remote-0.1.0-windows-x64-setup.exe',
    );
    expect(body).toContain(
      'https://github.com/vnt-dev/vnt-remote-app/releases/download/v0.1.0-beta.1%2Bbuild/VNTRemote-arm64-v8a-release.apk',
    );
    const stale = body.replaceAll('v0.1.0-beta.1%2Bbuild', 'untagged-abcdef');
    expect(appendDownloadTable({ ...draft, body: stale }, android, target)).toBe(body);
  });

  it('still rejects missing desktop artifacts', () => {
    expect(() => appendDownloadTable({ ...desktop, assets: [] }, android, source)).toThrow(
      'Expected one Windows 安装版 asset',
    );
  });
});

describe('Android release lookup', () => {
  beforeEach(() => {
    vi.mocked(execFileSync).mockReset();
  });

  it('queries the exact version tag in the Android repository', () => {
    vi.mocked(execFileSync).mockReturnValue(JSON.stringify(android));
    expect(findAndroidRelease('vnt-dev/vnt-remote-app', 'v0.1.0')).toEqual(android);
    expect(execFileSync).toHaveBeenCalledWith(
      'gh',
      ['api', 'repos/vnt-dev/vnt-remote-app/releases/tags/v0.1.0'],
      expect.any(Object),
    );
  });

  it('skips a missing release', () => {
    vi.mocked(execFileSync).mockImplementation(() => {
      throw Object.assign(new Error('Not Found'), { stderr: 'gh: Not Found (HTTP 404)' });
    });
    expect(findAndroidRelease('vnt-dev/vnt-remote-app', 'v0.1.0')).toBeNull();
  });

  it('reports other lookup failures', () => {
    vi.mocked(execFileSync).mockImplementation(() => {
      throw Object.assign(new Error('Forbidden'), { stderr: 'gh: Forbidden (HTTP 403)' });
    });
    expect(() => findAndroidRelease('vnt-dev/vnt-remote-app', 'v0.1.0')).toThrow('Forbidden');
  });
});
