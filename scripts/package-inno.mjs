import { Buffer } from 'node:buffer';
import { execFileSync } from 'node:child_process';
import console from 'node:console';
import {
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
} from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import process from 'node:process';
import { stageVideoLicenses } from './stage-video-runtime.mjs';

const bundleTypeMarker = Buffer.from('__TAURI_BUNDLE_TYPE_VAR_UNK');

export function assertGenericUpdaterBinary(binary) {
  const occurrences = countOccurrences(binary, bundleTypeMarker);
  if (occurrences !== 1) {
    throw new Error(`Expected one generic Tauri updater marker, found ${occurrences}`);
  }
}

function countOccurrences(buffer, needle) {
  let count = 0;
  let index = 0;
  while ((index = buffer.indexOf(needle, index)) !== -1) {
    count += 1;
    index += needle.length;
  }
  return count;
}

export function stageInnoPayload({ root, target, version }) {
  const bundleDirectory = resolve(root, 'target/release/bundle/inno');
  const stageDirectory = join(bundleDirectory, 'stage');
  const mainBinary = resolve(root, 'target/release/vnt-remote.exe');
  const serviceBinary = resolve(root, `src-tauri/binaries/vnt-service-${target}.exe`);
  const runtimeDirectory = resolve(root, 'src-tauri/native-runtime');
  const runtimeLibraries = readdirSync(runtimeDirectory).filter((name) => name.endsWith('.dll'));

  if (runtimeLibraries.length === 0) {
    throw new Error(`No native runtime DLLs found in ${runtimeDirectory}`);
  }

  const binary = readFileSync(mainBinary);
  assertGenericUpdaterBinary(binary);

  rmSync(stageDirectory, { recursive: true, force: true });
  mkdirSync(join(stageDirectory, 'licenses'), { recursive: true });
  copyFileSync(mainBinary, join(stageDirectory, 'vnt-remote.exe'));
  copyFileSync(serviceBinary, join(stageDirectory, 'vnt-service.exe'));
  copyFileSync(
    join(runtimeDirectory, 'vnt-x264-worker.exe'),
    join(stageDirectory, 'vnt-x264-worker.exe'),
  );

  for (const library of runtimeLibraries) {
    copyFileSync(join(runtimeDirectory, library), join(stageDirectory, library));
  }

  stageVideoLicenses(join(runtimeDirectory, 'licenses'), join(stageDirectory, 'licenses'));
  cpSync(resolve(root, 'src-tauri/licenses'), join(stageDirectory, 'licenses'), {
    recursive: true,
    force: true,
  });

  for (const [source, name] of [
    ['vendor/vnt-core/LICENSE', 'vnt-core-LICENSE.txt'],
    ['vendor/opus/COPYING', 'opus-COPYING.txt'],
    ['vendor/gpui/LICENSE-APACHE', 'GPUI-LICENSE-APACHE.txt'],
  ]) {
    copyFileSync(resolve(root, source), join(stageDirectory, 'licenses', name));
  }

  const versionLabel = version.replaceAll(/[\\/:*?"<>|]/g, '-');
  if (!versionLabel) throw new Error('Application version is empty');
  return {
    bundleDirectory,
    stageDirectory,
    installerPath: join(bundleDirectory, `vnt-remote-${versionLabel}-windows-x64-setup.exe`),
    updaterPath: join(bundleDirectory, `vnt-remote-${versionLabel}-windows-x64-update.exe`),
  };
}

function findInnoCompiler() {
  const candidates = [
    process.env.INNO_SETUP_COMPILER,
    join(process.env['ProgramFiles(x86)'] || 'C:\\Program Files (x86)', 'Inno Setup 6', 'ISCC.exe'),
    join(process.env.ProgramFiles || 'C:\\Program Files', 'Inno Setup 6', 'ISCC.exe'),
  ].filter(Boolean);
  return candidates.find((candidate) => existsSync(candidate)) || 'ISCC.exe';
}

export function compileInnoInstallers({ root, version, compiler = findInnoCompiler() }) {
  const installerScript = resolve(root, 'src-tauri/installer/vnt-remote.iss');
  const installerDirectory = dirname(installerScript);
  execFileSync(compiler, [`/DAppVersion=${version}`, installerScript], {
    cwd: installerDirectory,
    stdio: 'inherit',
  });
  execFileSync(compiler, [`/DAppVersion=${version}`, '/DUpdateInstaller=1', installerScript], {
    cwd: installerDirectory,
    stdio: 'inherit',
  });
}

function main() {
  if (process.platform !== 'win32') {
    throw new Error('Inno Setup packages can only be compiled on Windows');
  }

  const root = resolve('.');
  const { version } = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'));
  const target =
    process.env.TAURI_ENV_TARGET_TRIPLE ||
    execFileSync('rustc', ['-vV'], { encoding: 'utf8' }).match(/^host: (.+)$/m)?.[1];
  if (!target?.includes('x86_64-pc-windows-msvc')) {
    throw new Error(`Expected x64 MSVC Windows build target, received ${target || 'unknown'}`);
  }

  const outputs = stageInnoPayload({ root, target, version });
  compileInnoInstallers({ root, version });
  for (const output of [outputs.installerPath, outputs.updaterPath]) {
    if (!existsSync(output)) throw new Error(`Inno Setup did not create ${output}`);
  }
  console.log(`Inno Setup installer: ${outputs.installerPath}`);
  console.log(`Inno Setup updater: ${outputs.updaterPath}`);
}

if (process.argv[1] && resolve(process.argv[1]) === resolve('scripts/package-inno.mjs')) main();
