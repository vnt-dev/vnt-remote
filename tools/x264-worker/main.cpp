// SPDX-License-Identifier: GPL-2.0-or-later
// Standalone YUV4MPEG2 to framed Annex B encoder.
#include <windows.h>
#include <fcntl.h>
#include <io.h>
#include <stdint.h>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <vector>
#include "x264.h"

#define STRINGIFY_IMPL(name) #name
#define STRINGIFY(name) STRINGIFY_IMPL(name)

template <typename T> T symbol(HMODULE module, const char* name) {
    auto pointer = GetProcAddress(module, name);
    if (!pointer) {
        std::fprintf(stderr, "Missing x264 function %s\n", name);
        std::exit(1);
    }
    return reinterpret_cast<T>(pointer);
}

int wmain(int argc, wchar_t** argv) {
    if (argc != 8) {
        std::fprintf(stderr, "Usage: vnt-x264-worker DLL width height fps target-kbps peak-kbps keyint\n");
        return 2;
    }
    const auto library = std::filesystem::path(argv[1]);
    const int width = _wtoi(argv[2]);
    const int height = _wtoi(argv[3]);
    const int fps = _wtoi(argv[4]);
    const int target = _wtoi(argv[5]);
    const int peak = _wtoi(argv[6]);
    const int gop = _wtoi(argv[7]);
    if (!library.is_absolute() || width < 2 || height < 2 || width > 16384 || height > 16384 ||
        int64_t(width) * height > 64 * 1024 * 1024 ||
        (width | height) % 2 || fps < 1 || fps > 144 || target < 100 || peak < target ||
        peak > 500000 || gop < 1) {
        return 2;
    }

    HMODULE module = LoadLibraryExW(library.c_str(), nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!module) return 1;
    const auto preset = symbol<decltype(&x264_param_default_preset)>(module, "x264_param_default_preset");
    const auto open = symbol<decltype(&x264_encoder_open)>(module, STRINGIFY(x264_encoder_open));
    const auto encode = symbol<decltype(&x264_encoder_encode)>(module, "x264_encoder_encode");
    const auto close = symbol<decltype(&x264_encoder_close)>(module, "x264_encoder_close");
    const auto init = symbol<decltype(&x264_picture_init)>(module, "x264_picture_init");

    x264_param_t param{};
    if (preset(&param, "veryfast", "zerolatency") != 0) return 1;
    param.i_log_level = X264_LOG_ERROR;
    param.i_width = width;
    param.i_height = height;
    param.i_fps_num = fps;
    param.i_fps_den = 1;
    param.i_timebase_num = 1;
    param.i_timebase_den = fps;
    param.i_csp = X264_CSP_I420;
    param.i_bitdepth = 8;
    // Matches the host's limited-range BT.709 BGRA conversion.
    param.vui.b_fullrange = 0;
    param.vui.i_colorprim = 1;
    param.vui.i_transfer = 1;
    param.vui.i_colmatrix = 1;
    param.i_threads = 4;
    param.b_annexb = 1;
    param.b_repeat_headers = 1;
    param.b_open_gop = 0;
    param.i_keyint_min = gop;
    param.i_keyint_max = gop;
    param.i_scenecut_threshold = 0;
    param.rc.i_rc_method = X264_RC_ABR;
    param.rc.i_bitrate = target;
    param.rc.i_vbv_max_bitrate = peak;
    param.rc.i_vbv_buffer_size = target;
    x264_t* session = open(&param);
    if (!session) return 1;

    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
    char header[128], expected[128];
    std::snprintf(expected, sizeof(expected), "YUV4MPEG2 W%d H%d F%d:1 Ip A1:1 C420\n", width, height, fps);
    if (!std::fgets(header, sizeof(header), stdin) || std::strcmp(header, expected) != 0 ||
        std::fputs("X264 READY\r\n", stdout) < 0 || std::fflush(stdout) != 0) {
        close(session);
        return 1;
    }

    const size_t luma = size_t(width) * height;
    std::vector<uint8_t> buffer(luma * 3 / 2);
    x264_picture_t picture{};
    init(&picture);
    picture.img.i_csp = X264_CSP_I420;
    picture.img.i_plane = 3;
    picture.img.i_stride[0] = width;
    picture.img.i_stride[1] = picture.img.i_stride[2] = width / 2;
    picture.img.plane[0] = buffer.data();
    picture.img.plane[1] = buffer.data() + luma;
    picture.img.plane[2] = buffer.data() + luma / 4;

    int status = 0;
    while (std::fgets(header, sizeof(header), stdin)) {
        const bool idr = std::strcmp(header, "FRAME XIDR=1\n") == 0;
        if ((!idr && std::strcmp(header, "FRAME\n") != 0) ||
            std::fread(buffer.data(), 1, buffer.size(), stdin) != buffer.size()) {
            status = 1;
            break;
        }
        picture.i_type = idr ? X264_TYPE_IDR : X264_TYPE_AUTO;
        x264_picture_t output{};
        x264_nal_t* nals = nullptr;
        int count = 0;
        const int bytes = encode(session, &nals, &count, &picture, &output);
        if (bytes <= 0 || count <= 0 || output.i_pts != picture.i_pts ||
            std::fprintf(stdout, "--frame\r\nContent-Type: video/H264\r\nContent-Length: %d\r\n\r\n", bytes) < 0 ||
            std::fwrite(nals[0].p_payload, 1, bytes, stdout) != size_t(bytes) ||
            std::fwrite("\r\n", 1, 2, stdout) != 2 || std::fflush(stdout) != 0) {
            status = 1;
            break;
        }
        ++picture.i_pts;
    }
    if (std::ferror(stdin)) status = 1;
    close(session);
    FreeLibrary(module);
    return status;
}
