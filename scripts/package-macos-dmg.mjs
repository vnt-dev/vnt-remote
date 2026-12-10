import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, renameSync, rmSync, symlinkSync } from 'node:fs';
import { basename, dirname, join } from 'node:path';

export function packageMacosDmg(app, output) {
  const staging = mkdtempSync(join(dirname(output), '.dmg-'));
  try {
    const contents = join(staging, 'contents');
    const image = join(staging, 'VNT Remote.dmg');
    mkdirSync(contents);
    execFileSync('/usr/bin/ditto', [app, join(contents, basename(app))], { stdio: 'inherit' });
    symlinkSync('/Applications', join(contents, 'Applications'));

    execFileSync(
      '/usr/bin/hdiutil',
      [
        'create',
        '-fs',
        'HFS+',
        '-format',
        'UDZO',
        '-volname',
        'VNT Remote',
        '-srcfolder',
        contents,
        image,
      ],
      { stdio: 'inherit' },
    );
    execFileSync('/usr/bin/hdiutil', ['verify', image], { stdio: 'inherit' });
    renameSync(image, output);
  } finally {
    rmSync(staging, { recursive: true, force: true });
  }
}
