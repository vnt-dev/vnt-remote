import { afterEach, describe, expect, it } from 'vitest';
import { mkdtempSync, mkdirSync, writeFileSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { stageVideoRuntime } from './stage-video-runtime.mjs';
const temporary = [];
afterEach(() => {
  for (const directory of temporary.splice(0)) rmSync(directory, { recursive: true, force: true });
});
function fixture(mac) {
  const root = mkdtempSync(join(tmpdir(), 'vnt-video-runtime-'));
  temporary.push(root);
  const sdkPath = join(root, 'sdk'),
    output = join(root, 'output');
  for (const directory of ['bin', 'lib', 'runtime', 'licenses'])
    mkdirSync(join(sdkPath, directory), { recursive: true });
  for (const file of mac
    ? ['libavcodec.63.dylib', 'libavutil.61.dylib']
    : ['avcodec-63.dll', 'avutil-61.dll', 'libvpl.dll', 'vnt-x264-worker.exe'])
    writeFileSync(join(sdkPath, mac ? 'lib' : 'bin', file), file);
  writeFileSync(join(sdkPath, 'runtime', 'vcruntime140.dll'), 'CRT');
  writeFileSync(join(sdkPath, 'licenses', 'FFmpeg-LGPL-2.1.txt'), 'license');
  writeFileSync(join(sdkPath, 'licenses', 'VPL.txt'), 'VPL license');
  if (!mac) {
    mkdirSync(join(sdkPath, 'licenses', 'x264-worker'));
    writeFileSync(join(sdkPath, 'licenses', 'x264-worker', 'COPYING'), 'x264 worker license');
  }
  return { sdkPath, output };
}
describe('native video distribution', () => {
  it('ships the worker, Windows decoder DLLs, and app-local CRT beside the app', () => {
    const { sdkPath, output } = fixture(false);
    stageVideoRuntime(output, { sdkPath, mac: false });
    expect(readdirSync(output).sort()).toEqual([
      'avcodec-63.dll',
      'avutil-61.dll',
      'libvpl.dll',
      'licenses',
      'vcruntime140.dll',
      'vnt-x264-worker.exe',
    ]);
    expect(readFileSync(join(output, 'licenses', 'FFmpeg-LGPL-2.1.txt'), 'utf8')).toBe('license');
  });
  it('stages only versioned macOS dylibs for inside-out signing', () => {
    const { sdkPath, output } = fixture(true);
    writeFileSync(join(sdkPath, 'lib', 'libavcodec.dylib'), 'unversioned');
    expect(stageVideoRuntime(output, { sdkPath, mac: true })).toHaveLength(2);
    expect(readdirSync(output).sort()).toEqual([
      'libavcodec.63.dylib',
      'libavutil.61.dylib',
      'licenses',
    ]);
  });
  it('fails packaging when the decoder SDK is incomplete', () => {
    const { sdkPath, output } = fixture(false);
    rmSync(join(sdkPath, 'bin', 'avcodec-63.dll'));
    expect(() => stageVideoRuntime(output, { sdkPath, mac: false })).toThrow(
      'Incomplete video runtime',
    );
  });
  it('keeps macOS license scripts in Resources outside the signed code directory', () => {
    const { sdkPath, output } = fixture(true);
    const frameworks = join(output, 'Contents', 'Frameworks');
    const licensesDestination = join(output, 'Contents', 'Resources', 'licenses');
    writeFileSync(
      join(sdkPath, 'licenses', 'native-video-build-recipe.py'),
      '#!/usr/bin/env python3',
    );
    stageVideoRuntime(frameworks, { sdkPath, mac: true, licensesDestination });
    expect(readdirSync(frameworks).sort()).toEqual(['libavcodec.63.dylib', 'libavutil.61.dylib']);
    expect(readFileSync(join(licensesDestination, 'native-video-build-recipe.py'), 'utf8')).toBe(
      '#!/usr/bin/env python3',
    );
    expect(readFileSync(join(licensesDestination, 'FFmpeg-LGPL-2.1.txt'), 'utf8')).toBe('license');
  });
  it('rejects a cached decoder-only SDK instead of shipping a broken QSV runtime', () => {
    const { sdkPath, output } = fixture(false);
    rmSync(join(sdkPath, 'bin', 'libvpl.dll'));
    expect(() => stageVideoRuntime(output, { sdkPath, mac: false })).toThrow(
      'Intel VPL dispatcher',
    );
  });
});
