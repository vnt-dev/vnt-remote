import { Buffer } from 'node:buffer';
import { existsSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';
import { assertGenericUpdaterBinary, stageInnoPayload } from './package-inno.mjs';

const temporaryDirectories = [];

function makeRepositoryFixture() {
  const root = mkdtempSync(join(tmpdir(), 'vnt-remote-inno-'));
  temporaryDirectories.push(root);
  const write = (path, contents) => {
    const fullPath = resolve(root, path);
    mkdirSync(join(fullPath, '..'), { recursive: true });
    writeFileSync(fullPath, contents);
  };
  write('target/release/vnt-remote.exe', `MZ${'__TAURI_BUNDLE_TYPE_VAR_UNK'}PE`);
  write('src-tauri/binaries/vnt-service-x86_64-pc-windows-msvc.exe', 'service');
  write('src-tauri/native-runtime/avcodec-61.dll', 'codec');
  write('src-tauri/native-runtime/avutil-59.dll', 'util');
  write('src-tauri/native-runtime/vnt-x264-worker.exe', 'x264 worker');
  write('src-tauri/native-runtime/licenses/x264-worker/COPYING', 'x264 worker license');
  write('src-tauri/native-runtime/licenses/VPL.txt', 'VPL license');
  write('src-tauri/native-runtime/licenses/x265-COPYING.txt', 'x265 license');
  write('src-tauri/licenses/openh264-LICENSE.txt', 'OpenH264 license');
  write('vendor/vnt-core/LICENSE', 'vnt license');
  write('vendor/opus/COPYING', 'opus license');
  write('vendor/gpui/LICENSE-APACHE', 'GPUI license');
  return root;
}

afterEach(() => {
  for (const directory of temporaryDirectories.splice(0)) {
    rmSync(directory, { recursive: true, force: true });
  }
});

describe('Inno Setup packaging', () => {
  it('stages the app, service, runtime DLLs, and all license groups', () => {
    const root = makeRepositoryFixture();
    const result = stageInnoPayload({
      root,
      target: 'x86_64-pc-windows-msvc',
      version: '0.2.0-beta.1',
    });

    expect(readFileSync(join(result.stageDirectory, 'vnt-remote.exe'), 'utf8')).toContain(
      '__TAURI_BUNDLE_TYPE_VAR_UNK',
    );
    expect(readFileSync(join(result.stageDirectory, 'vnt-service.exe'), 'utf8')).toBe('service');
    expect(readFileSync(join(result.stageDirectory, 'avcodec-61.dll'), 'utf8')).toBe('codec');
    expect(existsSync(join(result.stageDirectory, 'licenses/x265-COPYING.txt'))).toBe(false);
    expect(readFileSync(join(result.stageDirectory, 'vnt-x264-worker.exe'), 'utf8')).toBe(
      'x264 worker',
    );
    expect(readFileSync(join(result.stageDirectory, 'licenses/x264-worker/COPYING'), 'utf8')).toBe(
      'x264 worker license',
    );
    expect(readFileSync(join(result.stageDirectory, 'licenses/VPL.txt'), 'utf8')).toBe(
      'VPL license',
    );
    expect(readFileSync(join(result.stageDirectory, 'licenses/openh264-LICENSE.txt'), 'utf8')).toBe(
      'OpenH264 license',
    );
    expect(readFileSync(join(result.stageDirectory, 'licenses/vnt-core-LICENSE.txt'), 'utf8')).toBe(
      'vnt license',
    );
    expect(result.installerPath).toContain('vnt-remote-0.2.0-beta.1-windows-x64-setup.exe');
    expect(result.updaterPath).toContain('vnt-remote-0.2.0-beta.1-windows-x64-update.exe');
  });

  it('requires exactly one generic Tauri bundle marker', () => {
    expect(() => assertGenericUpdaterBinary(Buffer.from('no marker'))).toThrow(
      'Expected one generic Tauri updater marker',
    );
    expect(() =>
      assertGenericUpdaterBinary(
        Buffer.from('__TAURI_BUNDLE_TYPE_VAR_UNK __TAURI_BUNDLE_TYPE_VAR_UNK'),
      ),
    ).toThrow('Expected one generic Tauri updater marker');
  });
});
