import { cpSync, copyFileSync, mkdirSync, readdirSync, existsSync, rmSync } from 'node:fs';
import { resolve, join, basename } from 'node:path';
import process from 'node:process';

const removedLicenses = ['x265-COPYING.txt', 'x265-build-recipe.py', 'x265-source.json'];

export function stageVideoLicenses(source, destination) {
  for (const file of removedLicenses) rmSync(join(destination, file), { force: true });
  cpSync(source, destination, {
    recursive: true,
    filter: (path) => !removedLicenses.includes(basename(path)),
  });
}

export function stageVideoRuntime(
  destination,
  {
    mac = process.platform === 'darwin',
    sdkPath = process.env.VNT_VIDEO_SDK,
    licensesDestination = join(destination, 'licenses'),
  } = {},
) {
  const sdk = resolve(sdkPath || `.cache/native-video/${mac ? 'macos-arm64' : 'windows-x64'}`);
  const source = join(sdk, mac ? 'lib' : 'bin');
  const libraries = readdirSync(source).filter((name) =>
    mac ? /^libav(codec|util)\.\d+\.dylib$/.test(name) : /^av(codec|util)-\d+\.dll$/.test(name),
  );
  if (libraries.length !== 2) throw new Error(`Incomplete video runtime in ${source}`);
  if (!mac) {
    if (!existsSync(join(source, 'libvpl.dll')) || !existsSync(join(sdk, 'licenses', 'VPL.txt')))
      throw new Error('Intel VPL dispatcher or license missing; rebuild the codec SDK');
    if (
      !existsSync(join(source, 'vnt-x264-worker.exe')) ||
      !existsSync(join(sdk, 'licenses', 'x264-worker', 'COPYING'))
    )
      throw new Error('Independent x264 worker or license missing; rebuild the codec SDK');
    libraries.push('libvpl.dll');
  }
  mkdirSync(destination, { recursive: true });
  for (const library of libraries) copyFileSync(join(source, library), join(destination, library));
  if (!mac) {
    copyFileSync(join(source, 'vnt-x264-worker.exe'), join(destination, 'vnt-x264-worker.exe'));
    // Ship Microsoft's app-local CRT with the decoder DLLs, so a portable package
    // also works on a clean Windows machine without Visual Studio/VC redist.
    const crt = join(sdk, 'runtime');
    if (!existsSync(crt)) throw new Error('MSVC runtime missing; rebuild the video SDK');
    for (const library of readdirSync(crt).filter((name) => name.endsWith('.dll')))
      copyFileSync(join(crt, library), join(destination, library));
  }
  stageVideoLicenses(join(sdk, 'licenses'), licensesDestination);
  return libraries.map((name) => join(destination, basename(name)));
}

if (process.argv[1] && resolve(process.argv[1]) === resolve('scripts/stage-video-runtime.mjs')) {
  const destination = resolve('src-tauri/native-runtime');
  stageVideoRuntime(destination);
}
