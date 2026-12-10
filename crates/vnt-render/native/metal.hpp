#pragma once
#include "video.h"
#import <Metal/Metal.h>
#import <QuartzCore/CAMetalLayer.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <cstring>
#include <cstdlib>
#include <chrono>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <vector>

inline void metal_error(char *out, size_t size, const char *message) {
    if (size) { auto n=std::min(size-1,std::strlen(message)); std::memcpy(out,message,n);out[n]=0; }
}
inline void metal_check(bool ok, const char *message) {
    if (!ok) throw std::runtime_error(message);
}
struct MetalDevice {
    id<MTLDevice> device;
    id<MTLCommandQueue> queue;
    std::mutex mutex;
    std::atomic<bool> lost{false};
    explicit MetalDevice(id<MTLDevice> device = MTLCreateSystemDefaultDevice(), id<MTLCommandQueue> queue = nil)
        : device(device), queue(queue) {
        metal_check(device!=nil,"Cannot create Metal device");
        if (this->queue == nil) this->queue = [device newCommandQueueWithMaxCommandBufferCount:16];
        metal_check(this->queue!=nil,"Cannot create Metal command queue");
    }
};
using MetalHandle=std::shared_ptr<MetalDevice>;
inline id<MTLTexture> metal_texture(id<MTLDevice> device, MTLPixelFormat format,
    size_t width, size_t height, MTLStorageMode storage, MTLTextureUsage usage=MTLTextureUsageShaderRead) {
    auto desc=[MTLTextureDescriptor texture2DDescriptorWithPixelFormat:format width:width height:height mipmapped:NO];
    desc.storageMode=storage;desc.usage=usage;
    auto texture=[device newTextureWithDescriptor:desc];
    metal_check(texture!=nil,"Cannot allocate Metal texture");return texture;
}
