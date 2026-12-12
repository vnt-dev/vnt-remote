#!/usr/bin/env python3
"""Build the pinned Windows encoder SDK and Intel VPL dispatcher."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
CACHE = ROOT / '.cache/native-codec'
PREFIX = ROOT / '.cache/native-video/windows-x64'
SOURCES = {
    'nvenc': ('https://github.com/FFmpeg/nv-codec-headers.git', 'n13.0.19.0', 'e844e5b26f46bb77479f063029595293aa8f812d'),
    'AMF-headers': ('https://github.com/GPUOpen-LibrariesAndSDKs/AMF.git', 'v1.4.36', '16f7d73e0b45c473e903e46981ed0b91efc4c091'),
    'libvpl': ('https://github.com/intel/libvpl.git', 'v2.15.0', 'c45b5d786bf7cdabbe49ff1bab78693ad78feb78'),
}
WORKER = ROOT / 'tools/x264-worker'


def run(args):
    subprocess.run(list(map(str,args)), check=True, cwd=ROOT)


def prepare_x264_worker(video):
    build = CACHE / 'x264-worker'
    binary = PREFIX / 'bin/vnt-x264-worker.exe'
    notices = PREFIX / 'licenses/x264-worker'
    inputs = ['main.cpp', 'runtime.json', 'COPYING', 'README.md']
    headers = ['x264.h', 'x264_config.h']
    fingerprint = hashlib.sha256(b''.join((WORKER / name).read_bytes() for name in inputs)).hexdigest()
    stamp = build / 'recipe.sha256'
    if (binary.is_file() and stamp.is_file() and stamp.read_text() == fingerprint
            and all((notices / name).is_file() for name in inputs + headers)):
        return

    manifest = json.loads((WORKER / 'runtime.json').read_text(encoding='utf-8'))
    archive = CACHE / manifest['url'].rsplit('/', 1)[1]
    if not archive.is_file():
        with urllib.request.urlopen(manifest['url'], timeout=60) as response:
            contents = response.read(1024 * 1024 + 1)
        if hashlib.sha256(contents).hexdigest() != manifest['archive_sha256']:
            raise RuntimeError('x264 SDK archive checksum mismatch')
        archive.write_bytes(contents)
    if hashlib.sha256(archive.read_bytes()).hexdigest() != manifest['archive_sha256']:
        raise RuntimeError(f'x264 SDK archive checksum mismatch: {archive}')
    include = build / 'include'
    include.mkdir(parents=True, exist_ok=True)
    tar = Path(os.environ['SystemRoot']) / 'System32/tar.exe'
    for name in headers:
        contents = subprocess.check_output([tar, '-xOf', archive, f'ucrt64/include/{name}'])
        (include / name).write_bytes(contents)

    video.msvc_environment()
    binary.parent.mkdir(parents=True, exist_ok=True)
    run(['cl', '/nologo', '/std:c++17', '/EHsc', '/O2', '/MT', '/DNDEBUG', f'/I{include}',
         WORKER / 'main.cpp', f'/Fo{build / "worker.obj"}', f'/Fe{binary}'])
    notices.mkdir(parents=True, exist_ok=True)
    for name in inputs:
        shutil.copy2(WORKER / name, notices / name)
    for name in headers:
        shutil.copy2(include / name, notices / name)
    stamp.write_text(fingerprint)


def main():
    if sys.platform != 'win32': return
    CACHE.mkdir(parents=True,exist_ok=True)
    spec=importlib.util.spec_from_file_location('video_deps',ROOT/'scripts/build-video-deps.py')
    video=importlib.util.module_from_spec(spec);spec.loader.exec_module(video)
    prepare_x264_worker(video)
    stamp=PREFIX/'codec-manifest.json'
    manifest={'recipe':1,'sources':SOURCES}
    required=['bin/libvpl.dll','lib/vpl.lib','include/vpl/mfxvideo.h',
        'include/ffnvcodec/nvEncodeAPI.h','include/amf/core/Factory.h',
        'licenses/VPL.txt','licenses/AMF.txt','licenses/nv-codec-headers.txt',
        'licenses/native-codec-sources.json','licenses/native-codec-build-recipe.py']
    if stamp.exists() and json.loads(stamp.read_text())==json.loads(json.dumps(manifest)) and all((PREFIX/p).is_file() for p in required):
        shutil.copy2(__file__, PREFIX / 'licenses/native-codec-build-recipe.py')
        return
    for name,(url,tag,revision) in SOURCES.items():
        dest=CACHE/name
        if not dest.exists():
            args=['git','clone','--depth','1','--branch',tag]
            if name=='AMF-headers': args+=['--filter=blob:none','--sparse']
            run(args+[url,dest])
            if name=='AMF-headers':run(['git','-C',dest,'sparse-checkout','set','amf/public/include'])
        actual=subprocess.check_output(['git','-C',str(dest),'rev-parse','HEAD'],text=True).strip()
        if actual != revision:raise RuntimeError(f'{name}: unexpected revision {actual}')
    video.msvc_environment()
    run(['cmake','-S',CACHE/'libvpl','-B',CACHE/'vpl-build','-G','Ninja','-DCMAKE_BUILD_TYPE=Release','-DBUILD_SHARED_LIBS=ON','-DBUILD_TESTS=OFF','-DBUILD_EXAMPLES=OFF','-DINSTALL_EXAMPLES=OFF',f'-DCMAKE_INSTALL_PREFIX={PREFIX}'])
    run(['cmake','--build',CACHE/'vpl-build','--parallel','8'])
    run(['cmake','--install',CACHE/'vpl-build'])
    shutil.copytree(CACHE/'nvenc/include/ffnvcodec',PREFIX/'include/ffnvcodec',dirs_exist_ok=True)
    shutil.copytree(CACHE/'AMF-headers/amf/public/include',PREFIX/'include/amf',dirs_exist_ok=True)
    licenses=PREFIX/'licenses';licenses.mkdir(exist_ok=True)
    # NVIDIA distributes the MIT license in each header, without a LICENSE file.
    nv_header=(CACHE/'nvenc/include/ffnvcodec/nvEncodeAPI.h').read_text()
    (licenses/'nv-codec-headers.txt').write_text(nv_header[:nv_header.index('*/')+2]+'\n')
    for name,source in [('AMF',CACHE/'AMF-headers/LICENSE.txt'),('VPL',CACHE/'libvpl/LICENSE')]:
        shutil.copy2(source,licenses/(name+'.txt'))
    stamp.write_text(json.dumps(manifest,indent=2)+'\n')
    (licenses/'native-codec-sources.json').write_text(json.dumps(manifest,indent=2)+'\n')
    shutil.copy2(__file__,licenses/'native-codec-build-recipe.py')
    print('Native codec SDK ready:',PREFIX)
if __name__=='__main__': main()
