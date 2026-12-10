#include "metal.hpp"

// The queue is shared with the decoder's copy pass. All commits are ordered.
static const char *shader=R"(
#include <metal_stdlib>
using namespace metal;
struct Parameters { float4 crop, color, mode, cursor, hdr; };

float3 pq_nits(float3 v) {
    const float m1=2610.0/16384,m2=2523.0/32,c1=3424.0/4096,c2=2413.0/128,c3=2392.0/128;
    float3 p=pow(max(v,float3(0)),1/m2);
    return 10000*pow(max(p-c1,float3(0))/max(c2-c3*p,float3(.00001)),1/m1);
}
float3 gamut709(float3 c) {
    return float3(dot(c,float3(1.6605,-.5876,-.0728)),dot(c,float3(-.1246,1.1329,-.0083)),dot(c,float3(-.0182,-.1006,1.1187)));
}
float3 linear_srgb(float3 c) { return select(c/12.92,pow(max((c+.055)/1.055,float3(0)),2.4),c>float3(.04045)); }
float3 srgb(float3 c) { return select(c*12.92,1.055*pow(max(c,float3(0)),1/2.4)-.055,c>float3(.0031308)); }
float3 video_color(float3 rgb,float transfer,float linearOutput,float hdrDisplay) {
    if(transfer==16) {
        float3 nits=max(gamut709(pq_nits(rgb)),float3(0));
        if(hdrDisplay>0) return nits/80.0;
        // Reinhard extended white point at 1000 nits; retain highlight ordering.
        float3 x=nits/203.0;
        float3 mapped=x*(1+x/24.267)/(1+x);
        return linearOutput>0?clamp(mapped,0.0,1.0):srgb(clamp(mapped,0.0,1.0));
    }
    return linearOutput>0?linear_srgb(clamp(rgb,0.0,1.0)):clamp(rgb,0.0,1.0);
}

struct Vertex { float4 position [[position]]; float2 uv; float2 screen; };
vertex Vertex video_vertex(uint id [[vertex_id]], constant Parameters &p [[buffer(0)]]) {
    float2 uv=float2((id<<1)&2,id&2);
    return {float4(uv.x*2-1,1-uv.y*2,0,1),p.crop.xy+uv*p.crop.zw,uv};
}
fragment float4 video_fragment(Vertex v [[stage_in]], constant Parameters &p [[buffer(0)]],
    texture2d<float> y [[texture(0)]], texture2d<float> u [[texture(1)]],
    texture2d<float> z [[texture(2)]], texture2d<float> pointer [[texture(3)]],
    texture2d<float> invert [[texture(4)]]) {
    constexpr sampler s(coord::normalized,address::clamp_to_edge,filter::linear);
    float yy=y.sample(s,v.uv).r*p.mode.z;
    float2 cc=u.sample(s,v.uv).rg*p.mode.z;
    if(p.mode.x==0) cc.y=z.sample(s,v.uv).r*p.mode.z;
    yy=(yy-p.color.x)*p.color.y;cc=(cc-p.color.z)*p.color.w;
    float kr=p.mode.y==1?0.299:p.mode.y==2?0.2627:0.2126;
    float kb=p.mode.y==1?0.114:p.mode.y==2?0.0593:0.0722;
    float3 rgb=video_color(float3(yy+2*(1-kr)*cc.y,
        yy-2*kb*(1-kb)/(1-kr-kb)*cc.x-2*kr*(1-kr)/(1-kr-kb)*cc.y,
        yy+2*(1-kb)*cc.x),p.mode.w,p.hdr.x,p.hdr.y);
    if(p.cursor.z>0 && p.cursor.w>0) {
        float2 at=(v.screen-p.cursor.xy)/p.cursor.zw;
        if(all(at>=0) && all(at<1)) {
            uint2 texel=uint2(at*float2(pointer.get_width(),pointer.get_height()));
            float4 c=pointer.read(texel);uint3 mask=uint3(round(invert.read(texel).rgb*255));
            if(any(mask!=uint3(0))) { float3 base=p.hdr.x>0?srgb(clamp(rgb,0.0,1.0)):rgb; base=float3(uint3(round(base*255)) ^ mask)/255;rgb=p.hdr.x>0?linear_srgb(base):base; }
            rgb=mix(rgb,p.hdr.x>0?linear_srgb(c.rgb):c.rgb,c.a);
        }
    }
    return float4(rgb,1);
}
)";

struct MetalImage {
    std::array<id<MTLTexture>,3> planes{};
    std::vector<uint8_t> scratch;
};
static void upload(MetalDevice &gpu,const VntFrameInfo &f,MetalImage &image) {
    metal_check(f.width && f.height && (f.format<=5 || f.format==7 || f.format==8) && f.texture_width<=16384 && f.texture_height<=16384 &&
        uint64_t(f.crop_x)+f.width<=f.texture_width && uint64_t(f.crop_y)+f.height<=f.texture_height,"Invalid video geometry");
    bool ten=(f.format==2 || f.format==3 || f.format==7 || f.format==8),pair=f.format==1 || f.format==2 || f.format==4 || f.format==7;
    if(f.hardware) {
        for(int i=0;i<2;++i) {
            id<MTLTexture> texture=(__bridge id<MTLTexture>)f.textures[i];
            metal_check(texture && texture.device==gpu.device,"Decoded texture belongs to another device");
            image.planes[i]=texture;
        }
    } else {
        for(int i=0;i<(pair?2:3);++i) {
            size_t w=i && f.format<4?(f.texture_width+1)/2:f.texture_width,h=i && f.format<4?(f.texture_height+1)/2:f.texture_height;
            size_t row=w*(ten?2:1)*(i==1 && pair?2:1);
            metal_check(f.planes[i] && uint64_t(std::abs(int64_t(f.strides[i])))>=row,"Invalid video stride");
            auto format=i==1 && pair?(ten?MTLPixelFormatRG16Unorm:MTLPixelFormatRG8Unorm):(ten?MTLPixelFormatR16Unorm:MTLPixelFormatR8Unorm);
            auto &texture=image.planes[i];
            if(!texture || texture.width!=w || texture.height!=h || texture.pixelFormat!=format || texture.storageMode!=MTLStorageModeShared)
                texture=metal_texture(gpu.device,format,w,h,MTLStorageModeShared);
            const uint8_t *pixels=f.planes[i];size_t stride=size_t(f.strides[i]);
            if(f.strides[i]<0) {
                image.scratch.resize(row*h);
                for(size_t y=0;y<h;++y) std::memcpy(image.scratch.data()+y*row,pixels+ptrdiff_t(y)*f.strides[i],row);
                pixels=image.scratch.data();stride=row;
            }
            [texture replaceRegion:MTLRegionMake2D(0,0,w,h) mipmapLevel:0 withBytes:pixels bytesPerRow:stride];
        }
    }
}
struct MetalPainter {
    MetalHandle gpu;
    id<MTLRenderPipelineState> pipeline;
    MetalImage image;
    id<MTLTexture> cursor_color,cursor_invert;
    bool linear_output=false,hdr_display=false;
    uint64_t cursor_id=0;
    float cursor_rect[4]={};
    MetalPainter(MetalHandle device,MTLPixelFormat format):gpu(std::move(device)) {
        NSError *error=nil;
        auto library=[gpu->device newLibraryWithSource:[NSString stringWithUTF8String:shader] options:nil error:&error];
        if(!library) throw std::runtime_error(error.localizedDescription.UTF8String ?: "Metal shader compilation failed");
        auto desc=[MTLRenderPipelineDescriptor new];
        desc.vertexFunction=[library newFunctionWithName:@"video_vertex"];
        desc.fragmentFunction=[library newFunctionWithName:@"video_fragment"];
        desc.colorAttachments[0].pixelFormat=format;
        pipeline=[gpu->device newRenderPipelineStateWithDescriptor:desc error:&error];
        if(!pipeline) throw std::runtime_error(error.localizedDescription.UTF8String ?: "Metal pipeline creation failed");
        cursor_color=metal_texture(gpu->device,MTLPixelFormatRGBA8Unorm,1,1,MTLStorageModeShared);
        cursor_invert=metal_texture(gpu->device,MTLPixelFormatRGBA8Unorm,1,1,MTLStorageModeShared);
        uint32_t zero=0;
        for(auto t:{cursor_color,cursor_invert}) [t replaceRegion:MTLRegionMake2D(0,0,1,1) mipmapLevel:0 withBytes:&zero bytesPerRow:4];
    }
    void cursor(const VntCursor *value) {
        if(!value || !value->id) {std::fill(cursor_rect,cursor_rect+4,0.f);return;}
        metal_check(value->width && value->width<=256 && value->height && value->height<=256 && value->rgba,"Invalid cursor shape");
        if(cursor_id!=value->id) {
            auto color=metal_texture(gpu->device,MTLPixelFormatRGBA8Unorm,value->width,value->height,MTLStorageModeShared);
            auto invert=metal_texture(gpu->device,MTLPixelFormatRGBA8Unorm,value->width,value->height,MTLStorageModeShared);
            std::vector<uint8_t> zero(size_t(value->width)*value->height*4,0);
            auto region=MTLRegionMake2D(0,0,value->width,value->height);
            [color replaceRegion:region mipmapLevel:0 withBytes:value->rgba bytesPerRow:value->width*4];
            [invert replaceRegion:region mipmapLevel:0 withBytes:value->invert?value->invert:zero.data() bytesPerRow:value->width*4];
            cursor_color=color;cursor_invert=invert;cursor_id=value->id;
        }
        std::copy(value->rect,value->rect+4,cursor_rect);
    }
    void draw(id<MTLCommandBuffer> command,id<MTLTexture> target,const VntFrameInfo *f,const VntViewport &v,bool upload_frame=true) {
        auto pass=[MTLRenderPassDescriptor renderPassDescriptor];
        pass.colorAttachments[0].texture=target;
        pass.colorAttachments[0].loadAction=MTLLoadActionClear;
        pass.colorAttachments[0].storeAction=MTLStoreActionStore;
        pass.colorAttachments[0].clearColor=MTLClearColorMake(0,0,0,1);
        auto encoder=[command renderCommandEncoderWithDescriptor:pass];
        metal_check(encoder!=nil,"Cannot create Metal render encoder");
        // Close the encoder on every exception before discarding the command.
        try {
            size_t w=std::min(v.width,v.window_width>v.x?v.window_width-v.x:0),h=std::min(v.height,v.window_height>v.y?v.window_height-v.y:0);
            if(f && w && h) {
                if(upload_frame) upload(*gpu,*f,image);
                bool ten=(f->format==2 || f->format==3 || f->format==7 || f->format==8),pair=f->format==1 || f->format==2 || f->format==4 || f->format==7;
                float max=ten?1023.f:255.f,unit=ten?4.f:1.f;
                float params[20]={float(f->crop_x)/f->texture_width,float(f->crop_y)/f->texture_height,
                    float(f->width)/f->texture_width,float(f->height)/f->texture_height,
                    f->full_range?0.f:16.f*unit/max,f->full_range?1.f:max/(219.f*unit),128.f*unit/max,f->full_range?1.f:max/(224.f*unit),
                    pair?1.f:0.f,float(f->matrix),(f->format==2 || f->format==7)?65535.f/(1023.f*64.f):(f->format==3 || f->format==8)?65535.f/1023.f:1.f,float(f->transfer),0.f,0.f,0.f,0.f,float(linear_output),float(hdr_display),0.f,0.f};
                std::copy(cursor_rect,cursor_rect+4,params+12);
                [encoder setRenderPipelineState:pipeline];
                MTLViewport viewport={double(v.x),double(v.y),double(w),double(h),0,1};
                [encoder setViewport:viewport];
                [encoder setVertexBytes:params length:sizeof(params) atIndex:0];
                [encoder setFragmentBytes:params length:sizeof(params) atIndex:0];
                [encoder setFragmentTexture:image.planes[0] atIndex:0];
                [encoder setFragmentTexture:image.planes[1] atIndex:1];
                [encoder setFragmentTexture:image.planes[pair?0:2] atIndex:2];
                [encoder setFragmentTexture:cursor_color atIndex:3];
                [encoder setFragmentTexture:cursor_invert atIndex:4];
                [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            }
        } catch(...) {[encoder endEncoding];throw;}
        [encoder endEncoding];
    }
};
struct MetalCompletion {std::mutex mutex;uint64_t sequence=0;double milliseconds=-1;};
struct MetalDisplay {
    MetalHandle gpu;
    MetalPainter painter;
    CAMetalLayer *layer;
    id<CAMetalDrawable> drawable;
    uint64_t sequence=0;
    std::chrono::steady_clock::time_point submitted;
    std::shared_ptr<MetalCompletion> completion=std::make_shared<MetalCompletion>();
    MetalDisplay(MetalHandle device,void *raw):gpu(std::move(device)),painter(gpu,MTLPixelFormatRGBA16Float),layer((__bridge CAMetalLayer *)raw) {
        metal_check([layer isKindOfClass:[CAMetalLayer class]],"Missing CAMetalLayer");
        layer.device=gpu->device;layer.pixelFormat=MTLPixelFormatRGBA16Float;
        layer.wantsExtendedDynamicRangeContent=YES;
        CGColorSpaceRef space=CGColorSpaceCreateWithName(kCGColorSpaceExtendedLinearSRGB);layer.colorspace=space;CGColorSpaceRelease(space);
        painter.linear_output=true;
        // The compositor can still own the previous drawable after GPU completion.
        // A third surface avoids stalling acquisition across that hand-off; the
        // completion guard below still permits only one unfinished GPU submission.
        layer.framebufferOnly=YES;layer.maximumDrawableCount=3;layer.allowsNextDrawableTimeout=YES;layer.displaySyncEnabled=YES;
    }
    bool prepare(const VntViewport &v) {
        metal_check(!gpu->lost,"Metal device lost");
        if(!v.window_width || !v.window_height) return false;
        {std::lock_guard<std::mutex> lock(completion->mutex);
         if(completion->sequence<sequence) {
             if(std::chrono::steady_clock::now()-submitted>std::chrono::seconds(5)){gpu->lost=true;throw std::runtime_error("Metal presentation completion timed out");}
             return false;
         }}
        auto size=CGSizeMake(v.window_width,v.window_height);
        if(!CGSizeEqualToSize(layer.drawableSize,size)) {drawable=nil;layer.drawableSize=size;}
        // GPU completion protects reusable textures; the bounded drawable pool
        // provides presentation backpressure. Presented notifications can lag or
        // be skipped, so they must not gate acquisition of the next drawable.
        // Acquire before Rust chooses the newest frame, outside both queue locks.
        if(!drawable) drawable=[layer nextDrawable];
        return drawable!=nil;
    }
    uint64_t draw(const VntFrameInfo *frame,const VntViewport &v) {
        metal_check(drawable!=nil,"Metal drawable not acquired");
        auto state=completion;auto device=gpu;uint64_t seq=sequence+1;
        std::lock_guard<std::mutex> lock(gpu->mutex);
        auto command=[gpu->queue commandBuffer];metal_check(command!=nil,"Cannot create Metal command buffer");
        painter.draw(command,drawable.texture,frame,v);
        [command presentDrawable:drawable];
        [command addCompletedHandler:^(id<MTLCommandBuffer> buffer) {
            if(buffer.status==MTLCommandBufferStatusError) device->lost=true;
            std::lock_guard<std::mutex> guard(state->mutex);
            state->sequence=seq;
            if(buffer.GPUEndTime>=buffer.GPUStartTime && buffer.GPUStartTime>0)
                state->milliseconds=(buffer.GPUEndTime-buffer.GPUStartTime)*1000;
        }];
        [command commit];sequence=seq;submitted=std::chrono::steady_clock::now();drawable=nil;return seq;
    }
};

extern "C" void *vnt_gpu_create(char *error,size_t size) {
    @autoreleasepool {try {return new MetalHandle(std::make_shared<MetalDevice>());}catch(const std::exception &e){metal_error(error,size,e.what());return nullptr;}}
}
extern "C" void *vnt_gpu_from_metal(void *device, void *queue, char *error, size_t size) {
    @autoreleasepool {
        try {
            return new MetalHandle(std::make_shared<MetalDevice>((__bridge id<MTLDevice>)device, (__bridge id<MTLCommandQueue>)queue));
        } catch (const std::exception &e) { metal_error(error, size, e.what()); return nullptr; }
    }
}
extern "C" void *vnt_gpu_metal_painter_create(void *raw, char *error, size_t size) {
    @autoreleasepool {
        try {
            return new MetalPainter(*static_cast<MetalHandle *>(raw), MTLPixelFormatBGRA8Unorm);
        } catch (const std::exception &e) { metal_error(error, size, e.what()); return nullptr; }
    }
}
extern "C" void vnt_gpu_metal_painter_destroy(void *raw) {
    @autoreleasepool { delete static_cast<MetalPainter *>(raw); }
}
extern "C" int vnt_gpu_metal_paint(void *raw, void *command, void *target, const VntFrameInfo *frame,
                                   bool upload_frame, const VntViewport *viewport, const VntCursor *cursor,
                                   char *error, size_t size) {
    @autoreleasepool {
        try {
            auto &painter = *static_cast<MetalPainter *>(raw);
            auto texture = (__bridge id<MTLTexture>)target;
            metal_check(texture.pixelFormat == MTLPixelFormatBGRA8Unorm, "Unexpected GPUI drawable format");
            // Metal retains the old textures for submitted commands. New software
            // frames get fresh storage so CPU uploads cannot overwrite those commands.
            if (upload_frame && !frame->hardware) painter.image = {};
            painter.cursor(cursor);
            painter.draw((__bridge id<MTLCommandBuffer>)command, texture, frame, *viewport, upload_frame);
            return 0;
        } catch (const std::exception &e) { metal_error(error, size, e.what()); return -1; }
    }
}
extern "C" void vnt_gpu_destroy(void *raw) {delete static_cast<MetalHandle *>(raw);}
extern "C" int vnt_gpu_lost(void *raw,int invalidate) {auto gpu=*static_cast<MetalHandle *>(raw);if(invalidate)gpu->lost=true;return gpu->lost;}
extern "C" int vnt_gpu_wait(void *raw,uint32_t ms,char *error,size_t size) {
    @autoreleasepool {try {
        auto gpu=*static_cast<MetalHandle *>(raw);auto done=dispatch_semaphore_create(0);
        {std::lock_guard<std::mutex> lock(gpu->mutex);auto command=[gpu->queue commandBuffer];
         metal_check(command!=nil,"Cannot create Metal completion command");
         [command addCompletedHandler:^(id<MTLCommandBuffer> b){if(b.status==MTLCommandBufferStatusError)gpu->lost=true;dispatch_semaphore_signal(done);}];[command commit];}
        if(dispatch_semaphore_wait(done,dispatch_time(DISPATCH_TIME_NOW,int64_t(ms)*NSEC_PER_MSEC))!=0){gpu->lost=true;throw std::runtime_error("Metal completion timed out");}
        metal_check(!gpu->lost,"Metal device lost");return 0;
    }catch(const std::exception &e){metal_error(error,size,e.what());return -1;}}
}
extern "C" int vnt_gpu_import(void *raw,const VntFrameInfo *frame,char *error,size_t size) {
    @autoreleasepool {try {auto gpu=*static_cast<MetalHandle *>(raw);MetalImage image;upload(*gpu,*frame,image);return 0;}catch(const std::exception &e){metal_error(error,size,e.what());return -1;}}
}
extern "C" void *vnt_gpu_display_create(void *raw,void *window,char *error,size_t size) {
    @autoreleasepool {try {return new MetalDisplay(*static_cast<MetalHandle *>(raw),window);}catch(const std::exception &e){metal_error(error,size,e.what());return nullptr;}}
}
extern "C" void vnt_gpu_display_destroy(void *raw) {@autoreleasepool {delete static_cast<MetalDisplay *>(raw);}}
extern "C" int vnt_gpu_cursor(void *raw,const VntCursor *cursor,char *error,size_t size) {
    @autoreleasepool {try {static_cast<MetalDisplay *>(raw)->painter.cursor(cursor);return 0;}catch(const std::exception &e){metal_error(error,size,e.what());return -1;}}
}
extern "C" int vnt_gpu_prepare(void *raw,const VntViewport *v,char *error,size_t size) {
    @autoreleasepool {try {return static_cast<MetalDisplay *>(raw)->prepare(*v);}catch(const std::exception &e){metal_error(error,size,e.what());return -1;}}
}
extern "C" uint64_t vnt_gpu_draw(void *raw,const VntFrameInfo *frame,const VntViewport *v,char *error,size_t size) {
    @autoreleasepool {try {return static_cast<MetalDisplay *>(raw)->draw(frame,*v);}catch(const std::exception &e){metal_error(error,size,e.what());return 0;}}
}
extern "C" uint64_t vnt_gpu_completed(void *raw,double *milliseconds) {
    auto state=static_cast<MetalDisplay *>(raw)->completion;std::lock_guard<std::mutex> lock(state->mutex);*milliseconds=state->milliseconds;return state->sequence;
}
extern "C" int vnt_gpu_validation_pixels(void *raw,const VntFrameInfo *frame,const VntViewport *v,const VntCursor *cursor,uint8_t *out,size_t capacity,char *error,size_t size) {
    @autoreleasepool {try {
        metal_check(v->window_width && v->window_height && uint64_t(v->window_width)*v->window_height*4<=capacity,"Invalid validation output");
        auto gpu=*static_cast<MetalHandle *>(raw);MetalPainter painter(gpu,MTLPixelFormatRGBA8Unorm);painter.cursor(cursor);
        auto texture=metal_texture(gpu->device,MTLPixelFormatRGBA8Unorm,v->window_width,v->window_height,MTLStorageModeShared,MTLTextureUsageRenderTarget);
        {std::lock_guard<std::mutex> lock(gpu->mutex);auto command=[gpu->queue commandBuffer];metal_check(command!=nil,"Cannot create Metal validation command");
         painter.draw(command,texture,frame,*v);[command commit];}
        if(vnt_gpu_wait(raw,5000,error,size)<0)return -1;
        [texture getBytes:out bytesPerRow:v->window_width*4 fromRegion:MTLRegionMake2D(0,0,v->window_width,v->window_height) mipmapLevel:0];return 0;
    }catch(const std::exception &e){metal_error(error,size,e.what());return -1;}}
}
