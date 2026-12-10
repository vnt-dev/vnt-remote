import {
  mkdirSync,
  copyFileSync,
  readFileSync,
  existsSync,
  cpSync,
  mkdtempSync,
  renameSync,
} from 'node:fs';
import { resolve } from 'node:path';
import process from 'node:process';
import console from 'node:console';
import { execFileSync } from 'node:child_process';
import { packageMacosDmg } from './package-macos-dmg.mjs';
import { stageVideoRuntime } from './stage-video-runtime.mjs';

const { version } = JSON.parse(readFileSync('package.json', 'utf8'));
const root = resolve('target/release/bundle/portable');
mkdirSync(root, { recursive: true });
if (process.platform === 'darwin') {
  if (process.arch !== 'arm64') throw new Error('macOS release requires arm64');
  const app = resolve('target/release/bundle/macos/vnt-remote.app');
  if (!existsSync(app)) throw new Error(`Missing application bundle: ${app}`);
  const architecture = execFileSync(
    '/usr/bin/lipo',
    ['-archs', resolve(app, 'Contents/MacOS/vnt-remote')],
    { encoding: 'utf8' },
  ).trim();
  if (architecture !== 'arm64') throw new Error(`Expected arm64 application, got ${architecture}`);
  const libraries = stageVideoRuntime(resolve(app, 'Contents/Frameworks'), {
    licensesDestination: resolve(app, 'Contents/Resources/licenses'),
  });
  copyFileSync(
    resolve('vendor/gpui/LICENSE-APACHE'),
    resolve(app, 'Contents/Resources/licenses/GPUI-LICENSE-APACHE.txt'),
  );
  for (const library of libraries)
    execFileSync('/usr/bin/codesign', ['--force', '--sign', '-', library], { stdio: 'inherit' });
  execFileSync('/usr/bin/codesign', ['--force', '--sign', '-', app], { stdio: 'inherit' });
  execFileSync('/usr/bin/codesign', ['--verify', '--deep', '--strict', app], { stdio: 'inherit' });
  const diskImage = resolve(root, `vnt-remote-${version}-macos-arm64.dmg`);
  packageMacosDmg(app, diskImage);
  console.log(`macOS disk image: ${diskImage}`);
  execFileSync(
    '/usr/bin/ditto',
    [
      '-c',
      '-k',
      '--sequesterRsrc',
      '--keepParent',
      app,
      resolve(root, `vnt-remote-${version}-macos-arm64-portable.app.zip`),
    ],
    { stdio: 'inherit' },
  );
} else if (process.platform === 'win32') {
  const name = `vnt-remote-${version}-windows-x64-portable`;
  const staging = mkdtempSync(resolve(root, 'staging-'));
  const directory = resolve(staging, name);
  mkdirSync(directory);
  copyFileSync(resolve('target/release/vnt-remote.exe'), resolve(directory, 'vnt-remote.exe'));
  stageVideoRuntime(directory);
  cpSync(resolve('src-tauri/licenses'), resolve(directory, 'licenses'), { recursive: true });
  for (const [file, label] of [
    ['vendor/vnt-core/LICENSE', 'vnt-core'],
    ['vendor/kvazaar/LICENSE', 'kvazaar'],
    ['vendor/opus/COPYING', 'opus'],
    ['vendor/gpui/LICENSE-APACHE', 'GPUI'],
  ])
    copyFileSync(resolve(file), resolve(directory, 'licenses', `${label}-LICENSE.txt`));
  // tar.exe is the Windows inbox bsdtar and supports ZIP output.
  const tar = resolve(process.env.SystemRoot || 'C:/Windows', 'System32/tar.exe');
  const archive = resolve(staging, `${name}.zip`);
  execFileSync(tar, ['-a', '-c', '-f', archive, '-C', staging, name], {
    stdio: 'inherit',
  });
  // Never truncate the previous downloadable build before compression succeeds.
  let output = resolve(root, `${name}.zip`);
  try {
    renameSync(archive, output);
  } catch (error) {
    if (!existsSync(output) || !['EPERM', 'EACCES', 'EEXIST'].includes(error.code)) throw error;
    // Explorer, an antivirus scanner or another process may hold the old ZIP.
    // Publish a fresh name without removing or overwriting that previous build.
    const stamp = new Date().toISOString().replace(/[-:.]/g, '');
    output = resolve(root, `${name.replace(/-portable$/, '')}-${stamp}-portable.zip`);
    renameSync(archive, output);
    console.warn('Previous portable archive could not be replaced; retained the previous file.');
  }
  console.log(`Portable archive: ${output}`);
} else {
  throw new Error('Unsupported portable platform');
}
