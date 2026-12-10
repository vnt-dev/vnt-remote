#include "d3d11.hpp"
#include <array>
#include <chrono>
#include <thread>

// All immediate-context submissions, including FFmpeg decode/copy, use DxDevice::mutex.
// Only GPU timestamps are read in production. Pixel readback is an explicit test API.
static const char *shader = R"(
cbuffer Parameters : register(b0) { float4 crop; float4 color; float4 mode; float4 cursorRect; float4 hdr; };

float3 pq_nits(float3 v) {
    const float m1=2610.0/16384,m2=2523.0/32,c1=3424.0/4096,c2=2413.0/128,c3=2392.0/128;
    float3 p=pow(max(v,float3(0,0,0)),1/m2);
    return 10000*pow(max(p-c1,float3(0,0,0))/max(c2-c3*p,float3(.00001,.00001,.00001)),1/m1);
}
float3 gamut709(float3 c) {
    return float3(dot(c,float3(1.6605,-.5876,-.0728)),dot(c,float3(-.1246,1.1329,-.0083)),dot(c,float3(-.0182,-.1006,1.1187)));
}
float3 linear_srgb(float3 c) { return float3(c.r<=.04045?c.r/12.92:pow((c.r+.055)/1.055,2.4),c.g<=.04045?c.g/12.92:pow((c.g+.055)/1.055,2.4),c.b<=.04045?c.b/12.92:pow((c.b+.055)/1.055,2.4)); }
float3 srgb(float3 c) { return float3(c.r<=.0031308?12.92*c.r:1.055*pow(c.r,1/2.4)-.055,c.g<=.0031308?12.92*c.g:1.055*pow(c.g,1/2.4)-.055,c.b<=.0031308?12.92*c.b:1.055*pow(c.b,1/2.4)-.055); }
float3 video_color(float3 rgb,float transfer,float linearOutput,float hdrDisplay) {
    if(transfer==16) {
        float3 nits=max(gamut709(pq_nits(rgb)),float3(0,0,0));
        if(hdrDisplay>0) return nits/80.0;
        // Reinhard extended white point at 1000 nits; retain highlight ordering.
        float3 x=nits/203.0;
        float3 mapped=x*(1+x/24.267)/(1+x);
        return linearOutput>0?clamp(mapped,0.0,1.0):srgb(clamp(mapped,0.0,1.0));
    }
    return linearOutput>0?linear_srgb(clamp(rgb,0.0,1.0)):clamp(rgb,0.0,1.0);
}

Texture2D<float4> yplane : register(t0);
Texture2D<float2> uvplane : register(t1);
Texture2D<float> vplane : register(t2);
Texture2D<float4> cursorColor : register(t3);
Texture2D<float4> cursorInvert : register(t4);
SamplerState linearSampler : register(s0);
struct Vertex { float4 position : SV_POSITION; float2 uv : TEXCOORD0; float2 screen : TEXCOORD1; };
Vertex vs(uint id : SV_VertexID) {
    float2 uv = float2((id << 1) & 2, id & 2);
    Vertex o; o.position = float4(uv.x * 2 - 1, 1 - uv.y * 2, 0, 1);
    o.uv = crop.xy + uv * crop.zw; o.screen=uv; return o;
}
float4 ps(Vertex p) : SV_TARGET {
    float4 packed = yplane.Sample(linearSampler, p.uv);
    float yy = packed.r * mode.z;
    float2 cc = uvplane.Sample(linearSampler, p.uv) * mode.z;
    if (mode.x == 2) { yy=packed.b;cc=packed.gr; }
    if (mode.x == 3) { yy=packed.g;cc=packed.rb; }
    if (mode.x == 0) cc.y = vplane.Sample(linearSampler, p.uv) * mode.z;
    yy = (yy - color.x) * color.y; cc = (cc - color.z) * color.w;
    float kr = mode.y == 1 ? 0.299 : mode.y == 2 ? 0.2627 : 0.2126;
    float kb = mode.y == 1 ? 0.114 : mode.y == 2 ? 0.0593 : 0.0722;
    float r = yy + 2 * (1 - kr) * cc.y;
    float b = yy + 2 * (1 - kb) * cc.x;
    float g = yy - 2 * kb * (1 - kb) / (1 - kr - kb) * cc.x - 2 * kr * (1 - kr) / (1 - kr - kb) * cc.y;
    float3 rgb=video_color(float3(r,g,b),mode.w,hdr.x,hdr.y);
    if (cursorRect.z>0 && cursorRect.w>0) {
        float2 at=(p.screen-cursorRect.xy)/cursorRect.zw;
        if (all(at>=0) && all(at<1)) {
            uint width,height; cursorColor.GetDimensions(width,height);
            int3 texel=int3(at*float2(width,height),0);
            float4 pointer=cursorColor.Load(texel);
            uint3 mask=uint3(round(cursorInvert.Load(texel).rgb*255));
            if(any(mask)) { float3 base=hdr.x>0?srgb(saturate(rgb)):rgb;base=float3(uint3(round(base*255)) ^ mask)/255;rgb=hdr.x>0?linear_srgb(base):base; }
            rgb=lerp(rgb,hdr.x>0?linear_srgb(pointer.rgb):pointer.rgb,pointer.a);
        }
    }
    return float4(rgb,1);
})";

struct DxImage {
    std::vector<ComPtr<ID3D11Texture2D>> textures;
    std::array<ComPtr<ID3D11ShaderResourceView>, 3> views;
    std::vector<uint8_t> scratch;
};
static DxImage upload(DxDevice &gpu, const VntFrameInfo &info, DxImage *cache=nullptr) {
    if (!info.width || !info.height || info.format > 9 || info.texture_width > 16384 || info.texture_height > 16384 ||
        uint64_t(info.crop_x) + info.width > info.texture_width || uint64_t(info.crop_y) + info.height > info.texture_height)
        throw std::runtime_error("Invalid video geometry");
    DxImage image = cache ? std::move(*cache) : DxImage{};
    bool ten = (info.format == 2 || info.format == 3 || info.format >= 7), pair = info.format == 1 || info.format == 2 || info.format == 4 || info.format == 7;
    if (info.hardware) {
        auto texture = static_cast<ID3D11Texture2D *>(info.textures[0]);
        if (!texture) throw std::runtime_error("Missing D3D11 texture");
        ComPtr<ID3D11Device> owner; texture->GetDevice(&owner);
        if (owner.Get() != gpu.device.Get()) throw std::runtime_error("Decoded texture belongs to another device");
        image.textures.clear(); image.textures.push_back(texture);
        for (int i=0;i<((info.format==6 || info.format==9)?1:2);++i) {
            D3D11_SHADER_RESOURCE_VIEW_DESC desc = {};
            desc.Format = info.format==9 ? DXGI_FORMAT_R10G10B10A2_UNORM : info.format==6 ? DXGI_FORMAT_R8G8B8A8_UNORM : i ? (ten ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R8G8_UNORM) : (ten ? DXGI_FORMAT_R16_UNORM : DXGI_FORMAT_R8_UNORM);
            desc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D; desc.Texture2D.MipLevels = 1;
            dx_check(gpu.device->CreateShaderResourceView(texture, &desc, &image.views[i]));
        }
    } else {
        for (int i=0;i<(pair ? 2 : 3);++i) {
            UINT width = i && info.format<4 ? (info.texture_width+1)/2 : info.texture_width;
            UINT height = i && info.format<4 ? (info.texture_height+1)/2 : info.texture_height;
            size_t row = size_t(width) * (ten ? 2 : 1) * (i == 1 && pair ? 2 : 1);
            if (!info.planes[i] || uint64_t(std::abs(int64_t(info.strides[i]))) < row) throw std::runtime_error("Invalid video stride");
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width=width; desc.Height=height; desc.MipLevels=1; desc.ArraySize=1; desc.SampleDesc.Count=1;
            desc.Format = i == 1 && pair ? (ten ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R8G8_UNORM) : (ten ? DXGI_FORMAT_R16_UNORM : DXGI_FORMAT_R8_UNORM);
            desc.Usage=D3D11_USAGE_DEFAULT; desc.BindFlags=D3D11_BIND_SHADER_RESOURCE;
            if(image.textures.size()<=size_t(i)) image.textures.resize(i+1);
            auto &texture=image.textures[i]; D3D11_TEXTURE2D_DESC existing={};
            if(texture) texture->GetDesc(&existing);
            if(existing.Width!=width || existing.Height!=height || existing.Format!=desc.Format) {
                texture.Reset(); image.views[i].Reset();
                dx_check(gpu.device->CreateTexture2D(&desc,nullptr,&texture));
                dx_check(gpu.device->CreateShaderResourceView(texture.Get(),nullptr,&image.views[i]));
            }
            const uint8_t *pixels=info.planes[i]; UINT pitch=UINT(info.strides[i]);
            if(info.strides[i]<0) {
                image.scratch.resize(row*height);
                for(UINT y=0;y<height;++y) std::memcpy(image.scratch.data()+y*row,pixels+ptrdiff_t(y)*info.strides[i],row);
                pixels=image.scratch.data(); pitch=UINT(row);
            }
            gpu.context->UpdateSubresource(texture.Get(),0,nullptr,pixels,pitch,0);
        }
    }
    return image;
}

struct DxPainter {
    DxHandle gpu;
    ComPtr<ID3D11VertexShader> vertex;
    ComPtr<ID3D11PixelShader> pixel;
    ComPtr<ID3D11SamplerState> sampler;
    ComPtr<ID3D11Buffer> constants;
    std::array<DxImage,4> uploads;
    bool linear_output=false,hdr_display=false;
    uint64_t cursor_id=0;
    float cursor_rect[4]={};
    ComPtr<ID3D11ShaderResourceView> cursor_color,cursor_invert;
    explicit DxPainter(DxHandle device) : gpu(std::move(device)) {
        ComPtr<ID3DBlob> code, errors;
        dx_check(D3DCompile(shader,std::strlen(shader),"vnt-video",nullptr,nullptr,"vs","vs_5_0",D3DCOMPILE_OPTIMIZATION_LEVEL3,0,&code,&errors));
        dx_check(gpu->device->CreateVertexShader(code->GetBufferPointer(),code->GetBufferSize(),nullptr,&vertex));
        code.Reset(); errors.Reset();
        dx_check(D3DCompile(shader,std::strlen(shader),"vnt-video",nullptr,nullptr,"ps","ps_5_0",D3DCOMPILE_OPTIMIZATION_LEVEL3,0,&code,&errors));
        dx_check(gpu->device->CreatePixelShader(code->GetBufferPointer(),code->GetBufferSize(),nullptr,&pixel));
        D3D11_SAMPLER_DESC sd={}; sd.Filter=D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
        sd.AddressU=sd.AddressV=sd.AddressW=D3D11_TEXTURE_ADDRESS_CLAMP; sd.MaxLOD=D3D11_FLOAT32_MAX;
        dx_check(gpu->device->CreateSamplerState(&sd,&sampler));
        D3D11_BUFFER_DESC bd={}; bd.ByteWidth=80; bd.Usage=D3D11_USAGE_DEFAULT; bd.BindFlags=D3D11_BIND_CONSTANT_BUFFER;
        dx_check(gpu->device->CreateBuffer(&bd,nullptr,&constants));
    }
    void cursor(const VntCursor *value) {
        if (!value || !value->id) {std::fill(cursor_rect,cursor_rect+4,0.f);return;}
        if (!value->width || value->width>256 || !value->height || value->height>256 || !value->rgba)
            throw std::runtime_error("Invalid cursor shape");
        if(cursor_id!=value->id) {
            ComPtr<ID3D11ShaderResourceView> views[2];
            std::vector<uint8_t> zero(value->width*value->height*4,0);
            for(int i=0;i<2;++i) {
                D3D11_TEXTURE2D_DESC d={}; d.Width=value->width;d.Height=value->height;d.MipLevels=1;d.ArraySize=1;d.SampleDesc.Count=1;
                d.Format=DXGI_FORMAT_R8G8B8A8_UNORM;d.Usage=D3D11_USAGE_IMMUTABLE;d.BindFlags=D3D11_BIND_SHADER_RESOURCE;
                D3D11_SUBRESOURCE_DATA data={i?(value->invert?value->invert:zero.data()):value->rgba,value->width*4u,0};
                ComPtr<ID3D11Texture2D> texture;dx_check(gpu->device->CreateTexture2D(&d,&data,&texture));
                dx_check(gpu->device->CreateShaderResourceView(texture.Get(),nullptr,&views[i]));
            }
            cursor_color=views[0];cursor_invert=views[1];cursor_id=value->id;
        }
        std::copy(value->rect,value->rect+4,cursor_rect);
    }
    void draw(ID3D11RenderTargetView *target,const VntFrameInfo *info,const VntViewport &v,uint64_t slot=0) {
        auto ctx=gpu->context.Get();
        float black[4]={0,0,0,1}; ctx->ClearRenderTargetView(target,black);
        if (!info || !v.width || !v.height) return;
        auto image=upload(*gpu,*info,info->hardware?nullptr:&uploads[slot%uploads.size()]);
        bool ten=(info->format==2 || info->format==3 || info->format>=7); float max=ten?1023.f:255.f,unit=ten?4.f:1.f;
        float params[20]={float(info->crop_x)/info->texture_width,float(info->crop_y)/info->texture_height,
            float(info->width)/info->texture_width,float(info->height)/info->texture_height,
            info->full_range?0.f:16.f*unit/max,info->full_range?1.f:max/(219.f*unit),128.f*unit/max,info->full_range?1.f:max/(224.f*unit),
            info->format==9?3.f:info->format==6?2.f:(info->format==1 || info->format==2 || info->format==4 || info->format==7)?1.f:0.f,float(info->matrix),(info->format==2 || info->format==7)?65535.f/(1023.f*64.f):(info->format==3 || info->format==8)?65535.f/1023.f:1.f,float(info->transfer),0.f,0.f,0.f,0.f,float(linear_output),float(hdr_display),0.f,0.f};
        std::copy(cursor_rect,cursor_rect+4,params+12);
        ctx->UpdateSubresource(constants.Get(),0,nullptr,params,0,0);
        // The UI already computes letterboxing; preserve the exact viewport contract.
        float width=float(std::min(v.width,v.window_width>v.x?v.window_width-v.x:0));
        float height=float(std::min(v.height,v.window_height>v.y?v.window_height-v.y:0));
        if(width==0 || height==0)return;
        D3D11_VIEWPORT viewport={float(v.x),float(v.y),width,height,0,1};
        ctx->RSSetViewports(1,&viewport); ctx->OMSetRenderTargets(1,&target,nullptr);
        ctx->IASetInputLayout(nullptr); ctx->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx->VSSetShader(vertex.Get(),nullptr,0); ctx->PSSetShader(pixel.Get(),nullptr,0);
        auto cb=constants.Get(); ctx->VSSetConstantBuffers(0,1,&cb); ctx->PSSetConstantBuffers(0,1,&cb);
        auto ss=sampler.Get(); ctx->PSSetSamplers(0,1,&ss);
        // Never overwrite the cached planar V view when an NV12 frame uses the
        // same upload slot. The next planar frame may reuse its original texture.
        ID3D11ShaderResourceView *views[5]={image.views[0].Get(),image.views[1].Get(),
            (info->format==1 || info->format==2 || info->format==4 || info->format==7) ? image.views[0].Get() : image.views[2].Get(),cursor_color.Get(),cursor_invert.Get()};
        ctx->PSSetShaderResources(0,5,views); ctx->Draw(3,0);
        ID3D11ShaderResourceView *empty[5]={}; ctx->PSSetShaderResources(0,5,empty); ctx->OMSetRenderTargets(0,nullptr,nullptr);
        if(!info->hardware) uploads[slot%uploads.size()]=std::move(image);
    }
};
struct DxSubmission {
    uint64_t sequence;
    ComPtr<ID3D11Query> complete, disjoint, begin, end;
};
struct DxSwapChain {
    ComPtr<IDXGISwapChain2> chain;
    UINT width,height;
    bool hdr;
    HANDLE ready=nullptr;
    static constexpr UINT flags=DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

    DxSwapChain(IDXGIFactory2 *factory, ID3D11Device *device, HWND window, UINT w, UINT h, bool hdr_format)
        : width(w),height(h),hdr(hdr_format) {
        DXGI_SWAP_CHAIN_DESC1 desc={};
        desc.Width=width; desc.Height=height;
        desc.Format=hdr?DXGI_FORMAT_R16G16B16A16_FLOAT:DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.SampleDesc.Count=1; desc.BufferUsage=DXGI_USAGE_RENDER_TARGET_OUTPUT; desc.BufferCount=2;
        desc.SwapEffect=DXGI_SWAP_EFFECT_FLIP_DISCARD; desc.AlphaMode=DXGI_ALPHA_MODE_IGNORE;
        desc.Scaling=DXGI_SCALING_STRETCH; desc.Flags=flags;
        ComPtr<IDXGISwapChain1> initial;
        dx_check(factory->CreateSwapChainForHwnd(device,window,&desc,nullptr,nullptr,&initial));
        dx_check(factory->MakeWindowAssociation(window,DXGI_MWA_NO_ALT_ENTER));
        dx_check(initial.As(&chain));
        dx_check(chain->SetMaximumFrameLatency(1));
        if (hdr) set_colors();
        ready=chain->GetFrameLatencyWaitableObject();
        if (!ready) throw std::runtime_error("Missing swapchain frame latency event");
    }
    ~DxSwapChain() { CloseHandle(ready); }
    void set_colors() {
        ComPtr<IDXGISwapChain3> colors;
        dx_check(chain.As(&colors));
        const auto space=hdr?DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709:DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
        UINT support=0;
        dx_check(colors->CheckColorSpaceSupport(space,&support));
        if (!(support&DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT))
            throw std::runtime_error("Display color space unavailable");
        dx_check(colors->SetColorSpace1(space));
    }
    void resize(UINT w, UINT h, bool hdr_format) {
        const auto format=hdr_format?DXGI_FORMAT_R16G16B16A16_FLOAT:DXGI_FORMAT_B8G8R8A8_UNORM;
        dx_check(chain->ResizeBuffers(0,w,h,format,flags));
        const bool color_changed=hdr!=hdr_format;
        width=w; height=h; hdr=hdr_format;
        if (color_changed) set_colors();
    }
};
struct DxDisplay {
    DxHandle gpu;
    DxPainter painter;
    HWND window;
    ComPtr<IDXGIFactory2> factory;
    std::unique_ptr<DxSwapChain> swap;
    HMONITOR monitor=nullptr;
    ComPtr<IDXGIOutput6> output;
    bool acquired=false;
    uint64_t sequence=0,completed=0;
    double gpu_ms=-1;
    std::deque<DxSubmission> pending;
    DxDisplay(DxHandle device, HWND hwnd) : gpu(std::move(device)),painter(gpu),window(hwnd) {
        ComPtr<IDXGIDevice> dxgi; dx_check(gpu->device.As(&dxgi));
        ComPtr<IDXGIAdapter> adapter; dx_check(dxgi->GetAdapter(&adapter));
        dx_check(adapter->GetParent(IID_PPV_ARGS(&factory)));
    }
    bool monitor_supports_hdr() {
        HMONITOR current=MonitorFromWindow(window,MONITOR_DEFAULTTONEAREST);
        const bool refresh=!factory->IsCurrent();
        if (current!=monitor || refresh) {
            if (refresh) {
                ComPtr<IDXGIFactory2> updated;
                if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&updated)))) return false;
                factory=std::move(updated);
            }
            monitor=current;
            output.Reset();
            for (UINT i=0; !output; ++i) {
                ComPtr<IDXGIAdapter1> adapter;
                if (FAILED(factory->EnumAdapters1(i,&adapter))) break;
                for (UINT j=0; ; ++j) {
                    ComPtr<IDXGIOutput> candidate;
                    if (FAILED(adapter->EnumOutputs(j,&candidate))) break;
                    DXGI_OUTPUT_DESC desc={};
                    if (SUCCEEDED(candidate->GetDesc(&desc)) && desc.Monitor==monitor) {
                        candidate.As(&output);
                        break;
                    }
                }
            }
        }
        DXGI_OUTPUT_DESC1 desc={};
        return output && SUCCEEDED(output->GetDesc1(&desc)) && desc.ColorSpace==DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
    }
    void retire() {
        while (!pending.empty() && dx_complete(*gpu,pending.front().complete.Get())) {
            auto &p=pending.front(); UINT64 begin=0,end=0; D3D11_QUERY_DATA_TIMESTAMP_DISJOINT disjoint={};
            if (gpu->context->GetData(p.disjoint.Get(),&disjoint,sizeof(disjoint),D3D11_ASYNC_GETDATA_DONOTFLUSH)==S_OK && !disjoint.Disjoint && disjoint.Frequency &&
                gpu->context->GetData(p.begin.Get(),&begin,sizeof(begin),D3D11_ASYNC_GETDATA_DONOTFLUSH)==S_OK &&
                gpu->context->GetData(p.end.Get(),&end,sizeof(end),D3D11_ASYNC_GETDATA_DONOTFLUSH)==S_OK && end>=begin)
                gpu_ms=double(end-begin)*1000.0/disjoint.Frequency;
            completed=p.sequence; pending.pop_front();
        }
    }
    bool prepare(const VntViewport &v) {
        if (!v.window_width || !v.window_height) return false;
        {
            DxLock lock(gpu->mutex);
            if (gpu->lost()) throw std::runtime_error("D3D11 device lost");
            retire();
            if (pending.size()>=4) return false;
        }
        if (!swap || swap->width!=v.window_width || swap->height!=v.window_height) return true;
        // Do not hold the device/context mutex while waiting for DWM.
        if (acquired) return true;
        DWORD result=WaitForSingleObject(swap->ready,16);
        if (result==WAIT_FAILED) throw std::runtime_error("Swapchain wait failed");
        acquired=result==WAIT_OBJECT_0;
        return acquired;
    }
    uint64_t draw(const VntFrameInfo *info,const VntViewport &v) {
        DxLock lock(gpu->mutex);
        const bool hdr=info && info->transfer==16;
        // Standalone validation windows own one HWND swapchain. GPUI supplies
        // its existing back buffer through vnt_gpu_window_paint in the app.
        if (!swap) {
            swap=std::make_unique<DxSwapChain>(factory.Get(),gpu->device.Get(),window,v.window_width,v.window_height,hdr);
        } else if (swap->width!=v.window_width || swap->height!=v.window_height || swap->hdr!=hdr) {
            swap->resize(v.window_width,v.window_height,hdr);
        }
        auto chain=swap->chain.Get();
        painter.linear_output=hdr;
        painter.hdr_display=hdr && monitor_supports_hdr();
        ComPtr<ID3D11Texture2D> back; dx_check(chain->GetBuffer(0,IID_PPV_ARGS(&back)));
        ComPtr<ID3D11RenderTargetView> render_target; dx_check(gpu->device->CreateRenderTargetView(back.Get(),nullptr,&render_target));
        DxSubmission submission={++sequence,dx_query(*gpu,D3D11_QUERY_EVENT),dx_query(*gpu,D3D11_QUERY_TIMESTAMP_DISJOINT),dx_query(*gpu,D3D11_QUERY_TIMESTAMP),dx_query(*gpu,D3D11_QUERY_TIMESTAMP)};
        gpu->context->Begin(submission.disjoint.Get()); gpu->context->End(submission.begin.Get());
        painter.draw(render_target.Get(),info,v,sequence);
        gpu->context->End(submission.end.Get()); gpu->context->End(submission.disjoint.Get()); gpu->context->End(submission.complete.Get());
        pending.push_back(std::move(submission));
        acquired=false;
        dx_check(chain->Present(1,0));
        return sequence;
    }
};

extern "C" void *vnt_gpu_create(char *error,size_t size) {
    try {
        auto gpu=std::make_shared<DxDevice>(); D3D_FEATURE_LEVEL level;
        const D3D_FEATURE_LEVEL levels[]={D3D_FEATURE_LEVEL_11_1,D3D_FEATURE_LEVEL_11_0};
        dx_check(D3D11CreateDevice(nullptr,D3D_DRIVER_TYPE_HARDWARE,nullptr,D3D11_CREATE_DEVICE_BGRA_SUPPORT|D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            levels,2,D3D11_SDK_VERSION,&gpu->device,&level,&gpu->context));
        ComPtr<ID3D11Multithread> protection; dx_check(gpu->context.As(&protection)); protection->SetMultithreadProtected(TRUE);
        return new DxHandle(std::move(gpu));
    } catch(const std::exception &e) { dx_error(error,size,e.what()); return nullptr; }
}
extern "C" void *vnt_gpu_from_d3d11(void *device,char *error,size_t size) {
    try {
        auto gpu=std::make_shared<DxDevice>();
        gpu->device=static_cast<ID3D11Device *>(device);
        gpu->device->GetImmediateContext(&gpu->context);
        ComPtr<ID3D11Multithread> protection;
        dx_check(gpu->context.As(&protection));
        protection->SetMultithreadProtected(TRUE);
        return new DxHandle(std::move(gpu));
    } catch(const std::exception &e) { dx_error(error,size,e.what()); return nullptr; }
}

struct DxWindowPainter {
    DxHandle gpu;
    DxPainter painter;
    uint64_t sequence=0, completed=0;
    std::deque<std::pair<uint64_t,ComPtr<ID3D11Query>>> pending;

    explicit DxWindowPainter(DxHandle device):gpu(std::move(device)),painter(gpu){}
    void retire() {
        while(!pending.empty() && dx_complete(*gpu,pending.front().second.Get())) {
            completed=pending.front().first;
            pending.pop_front();
        }
    }
};
extern "C" void *vnt_gpu_window_painter_create(void *p,char *error,size_t size) {
    try {return new DxWindowPainter(*static_cast<DxHandle *>(p));}
    catch(const std::exception &e) {dx_error(error,size,e.what());return nullptr;}
}
extern "C" void vnt_gpu_window_painter_destroy(void *p) {delete static_cast<DxWindowPainter *>(p);}
extern "C" uint64_t vnt_gpu_window_paint(void *p,void *target,const VntFrameInfo *info,
    const VntViewport *viewport,const VntCursor *cursor,uint64_t *completed,char *error,size_t size) {
    try {
        auto window=static_cast<DxWindowPainter *>(p);
        auto &gpu=*window->gpu;
        DxLock lock(gpu.mutex);
        if(gpu.lost())throw std::runtime_error("D3D11 device lost");
        window->retire(); *completed=window->completed;
        auto query=dx_query(gpu,D3D11_QUERY_EVENT);
        window->painter.cursor(cursor);
        gpu.context->OMSetBlendState(nullptr,nullptr,~0u);
        gpu.context->OMSetDepthStencilState(nullptr,0);
        gpu.context->RSSetState(nullptr);
        const auto seq=++window->sequence;
        window->painter.draw(static_cast<ID3D11RenderTargetView *>(target),info,*viewport,seq);
        gpu.context->End(query.Get());
        window->pending.emplace_back(seq,std::move(query));
        return seq;
    } catch(const std::exception &e) {dx_error(error,size,e.what());return 0;}
}
extern "C" void vnt_gpu_destroy(void *p) { delete static_cast<DxHandle *>(p); }
extern "C" int vnt_gpu_lost(void *p,int invalidate) { auto gpu=*static_cast<DxHandle *>(p); DxLock lock(gpu->mutex); if(invalidate) gpu->invalidated=true; return gpu->lost(); }
extern "C" int vnt_gpu_wait(void *p,uint32_t milliseconds,char *error,size_t size) {
    try {
        auto gpu=*static_cast<DxHandle *>(p); ComPtr<ID3D11Query> query;
        {DxLock lock(gpu->mutex); query=dx_query(*gpu,D3D11_QUERY_EVENT); gpu->context->End(query.Get()); gpu->context->Flush();}
        auto end=std::chrono::steady_clock::now()+std::chrono::milliseconds(milliseconds);
        for(;;) { {DxLock lock(gpu->mutex); if(gpu->lost()) throw std::runtime_error("D3D11 device lost"); if(dx_complete(*gpu,query.Get())) return 0;}
            if(std::chrono::steady_clock::now()>=end) throw std::runtime_error("D3D11 completion timed out"); std::this_thread::sleep_for(std::chrono::milliseconds(1)); }
    } catch(const std::exception &e) { dx_error(error,size,e.what()); return -1; }
}
extern "C" int vnt_gpu_import(void *p,const VntFrameInfo *info,char *error,size_t size) {
    try {auto gpu=*static_cast<DxHandle *>(p); DxLock lock(gpu->mutex); auto image=upload(*gpu,*info); return 0;}
    catch(const std::exception &e) {dx_error(error,size,e.what());return -1;}
}
extern "C" void *vnt_gpu_display_create(void *p,void *window,char *error,size_t size) {
    try {return new DxDisplay(*static_cast<DxHandle *>(p),static_cast<HWND>(window));}
    catch(const std::exception &e) {dx_error(error,size,e.what());return nullptr;}
}
extern "C" void vnt_gpu_display_destroy(void *p) {delete static_cast<DxDisplay *>(p);}
extern "C" int vnt_gpu_cursor(void *p,const VntCursor *cursor,char *error,size_t size) {
    try {auto display=static_cast<DxDisplay *>(p);DxLock lock(display->gpu->mutex);display->painter.cursor(cursor);return 0;}
    catch(const std::exception &e) {dx_error(error,size,e.what());return -1;}
}
extern "C" int vnt_gpu_prepare(void *p,const VntViewport *v,char *error,size_t size) {
    try {return static_cast<DxDisplay *>(p)->prepare(*v)?1:0;} catch(const std::exception &e) {dx_error(error,size,e.what());return -1;}
}
extern "C" uint64_t vnt_gpu_draw(void *p,const VntFrameInfo *info,const VntViewport *v,char *error,size_t size) {
    try {return static_cast<DxDisplay *>(p)->draw(info,*v);} catch(const std::exception &e) {dx_error(error,size,e.what());return 0;}
}
extern "C" uint64_t vnt_gpu_completed(void *p,double *milliseconds) {
    auto display=static_cast<DxDisplay *>(p); DxLock lock(display->gpu->mutex); display->retire(); *milliseconds=display->gpu_ms; return display->completed;
}
extern "C" int vnt_gpu_validation_pixels(void *p,const VntFrameInfo *info,const VntViewport *v,const VntCursor *cursor,uint8_t *out,size_t capacity,char *error,size_t size) {
    try {
        if(uint64_t(v->window_width)*v->window_height*4>capacity) throw std::runtime_error("Validation output too small");
        auto gpu=*static_cast<DxHandle *>(p); DxLock lock(gpu->mutex); DxPainter painter(gpu);painter.cursor(cursor);
        D3D11_TEXTURE2D_DESC desc={}; desc.Width=v->window_width;desc.Height=v->window_height;desc.MipLevels=1;desc.ArraySize=1;desc.SampleDesc.Count=1;
        desc.Format=DXGI_FORMAT_R8G8B8A8_UNORM;desc.BindFlags=D3D11_BIND_RENDER_TARGET;
        ComPtr<ID3D11Texture2D> texture,staging; dx_check(gpu->device->CreateTexture2D(&desc,nullptr,&texture));
        ComPtr<ID3D11RenderTargetView> target;dx_check(gpu->device->CreateRenderTargetView(texture.Get(),nullptr,&target));
        painter.draw(target.Get(),info,*v); desc.Usage=D3D11_USAGE_STAGING;desc.BindFlags=0;desc.CPUAccessFlags=D3D11_CPU_ACCESS_READ;
        dx_check(gpu->device->CreateTexture2D(&desc,nullptr,&staging));gpu->context->CopyResource(staging.Get(),texture.Get());
        D3D11_MAPPED_SUBRESOURCE map={};dx_check(gpu->context->Map(staging.Get(),0,D3D11_MAP_READ,0,&map));
        for(UINT y=0;y<desc.Height;++y) std::memcpy(out+size_t(y)*desc.Width*4,static_cast<uint8_t *>(map.pData)+size_t(y)*map.RowPitch,desc.Width*4);
        gpu->context->Unmap(staging.Get(),0);return 0;
    } catch(const std::exception &e) {dx_error(error,size,e.what());return -1;}
}
