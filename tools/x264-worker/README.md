# x264 编码进程

`vnt-x264-worker.exe` 是一个单独的 GPL-2.0-or-later 程序。它以普通管道接收 YUV4MPEG2 I420 输入，输出带长度的 H.264 Annex B 帧，并在每帧后刷新。输入帧可用 `FRAME XIDR=1` 扩展要求 IDR。Windows 的 VNT 主程序和服务以子进程调用该工具。[x264 软件许可](https://www.videolan.org/developers/x264.html)

`runtime.json` 固定了 MSYS2 Windows x64 运行库的版本和内容校验值。使用 Visual Studio x64 开发命令行，从该归档提取 `ucrt64/include/x264.h` 和 `ucrt64/include/x264_config.h` 后编译。运行时将已校验的 `ucrt64/bin/libx264-165.dll` 绝对路径作为第一个参数传入。上游的对应源码和 MSYS2 构建配方随该版本单独提供。[MSYS2 包信息](https://packages.msys2.org/packages/mingw-w64-ucrt-x86_64-libx264) · [对应源码包](https://mirror.msys2.org/mingw/sources/mingw-w64-x264-0.165.r3222.b35605a-3.src.tar.zst)

```bat
cl /nologo /std:c++17 /EHsc /O2 /MT /I ucrt64\include main.cpp /Fe:vnt-x264-worker.exe
```
