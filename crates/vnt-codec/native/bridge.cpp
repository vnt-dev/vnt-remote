#include "encoder.hpp"
#include <cstdio>
#include "hdr.hpp"

namespace {
struct ContextLock {
    ComPtr<ID3D11Multithread> multi;
    explicit ContextLock(ID3D11DeviceContext *context) {
        hr(context->QueryInterface(IID_PPV_ARGS(&multi)));
        multi->SetMultithreadProtected(TRUE);multi->Enter();
    }
    ~ContextLock(){multi->Leave();}
};
struct Encoder {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D11VideoDevice> video;
    ComPtr<ID3D11VideoContext> video_context;
    ComPtr<ID3D11VideoProcessorEnumerator> enumeration;
    ComPtr<ID3D11VideoProcessor> processor;
    ComPtr<ID3D11Texture2D> output,upload;
    ComPtr<ID3D11Device> shared_source_device;
    ComPtr<ID3D11Texture2D> shared_source,shared_input;
    ComPtr<IDXGIKeyedMutex> producer_mutex,consumer_mutex;
    struct DirectCapture { ComPtr<ID3D11Texture2D> source,texture; ComPtr<IDXGIKeyedMutex> mutex; };
    std::vector<DirectCapture> direct_capture;
    ComPtr<ID3D11VideoProcessorOutputView> output_view;
    std::unique_ptr<Backend> backend;
    Params params;
    Packet packet;
    EncodeStages stages;
    std::string name,identity;
    uint32_t source_width=0,source_height=0;
    DXGI_FORMAT source_format=DXGI_FORMAT_UNKNOWN;
    ColorTransform color;
    HdrPack hdr_pack;
    bool packed_hdr444=false;

    Encoder(ID3D11Device *source,const Params &p,int codec):params(p) {
        if(source){
            // DXGI AcquireNextFrame can wait on the capture device's driver
            // lock. Use the same adapter but a separate encoder context, with
            // the checked shared-texture handoff below as its GPU boundary.
            ComPtr<IDXGIDevice> source_dxgi;hr(source->QueryInterface(IID_PPV_ARGS(&source_dxgi)));
            ComPtr<IDXGIAdapter> source_adapter;hr(source_dxgi->GetAdapter(&source_adapter));
            hr(D3D11CreateDevice(source_adapter.Get(),D3D_DRIVER_TYPE_UNKNOWN,nullptr,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT|D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                nullptr,0,D3D11_SDK_VERSION,&device,nullptr,&context));
        }
        else hr(D3D11CreateDevice(nullptr,D3D_DRIVER_TYPE_HARDWARE,nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT|D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            nullptr,0,D3D11_SDK_VERSION,&device,nullptr,&context));
        {ContextLock guard(context.Get());}
        ComPtr<IDXGIDevice> dxgi;hr(device.As(&dxgi));ComPtr<IDXGIAdapter> adapter;hr(dxgi->GetAdapter(&adapter));
        DXGI_ADAPTER_DESC desc={};hr(adapter->GetDesc(&desc));LARGE_INTEGER driver={};
        adapter->CheckInterfaceSupport(__uuidof(IDXGIDevice),&driver);
        char key[160];std::snprintf(key,sizeof(key),"%04x:%04x:%08x:%08x:%lld:nv13-amf1.4.36-vpl2.15-r2",desc.VendorId,desc.DeviceId,
            unsigned(desc.AdapterLuid.HighPart),unsigned(desc.AdapterLuid.LowPart),driver.QuadPart);identity=key;
        if(p.hdr && codec!=2)throw std::runtime_error("HDR requires HEVC");
        packed_hdr444=p.hdr && p.full_chroma && desc.VendorId==0x8086;
        if(p.full_chroma && (codec!=2 || (desc.VendorId!=0x10de && !packed_hdr444)))throw std::runtime_error("HEVC 4:4:4 input unavailable on this backend");
        if(desc.VendorId==0x8086){name="QSV / VPL D3D11";backend=qsv(device.Get(),p,codec);if(backend->variable_bitrate())name+=" (VBR)";}
        else if(desc.VendorId==0x10de){name="NVENC D3D11";backend=nvenc(device.Get(),p,codec);}
        else if(desc.VendorId==0x1002){name="AMF D3D11";backend=amf_encoder(device.Get(),p,codec);}
        else throw std::runtime_error("Capture adapter has no native vendor encoder");
        hr(device.As(&video));hr(context.As(&video_context));
    }
    void prepare(uint32_t width,uint32_t height,DXGI_FORMAT format) {
        if(processor && source_width==width && source_height==height && source_format==format)return;
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc={};desc.InputFrameFormat=D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        desc.InputWidth=width;desc.InputHeight=height;desc.InputFrameRate={params.fps,1};
        desc.OutputWidth=params.width;desc.OutputHeight=params.height;desc.OutputFrameRate={params.fps,1};desc.Usage=D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
        ComPtr<ID3D11VideoProcessorEnumerator> next_enum;hr(video->CreateVideoProcessorEnumerator(&desc,&next_enum));
        UINT input_support=0,output_support=0;
        hr(next_enum->CheckVideoProcessorFormat(format,&input_support));
        hr(next_enum->CheckVideoProcessorFormat(params.full_chroma?DXGI_FORMAT_AYUV:DXGI_FORMAT_NV12,&output_support));
        if(!(input_support&D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT)||!(output_support&D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT))
            throw std::runtime_error("GPU input to negotiated YUV format conversion unavailable");
        ComPtr<ID3D11VideoProcessor> next;hr(video->CreateVideoProcessor(next_enum.Get(),0,&next));
        D3D11_TEXTURE2D_DESC texture={};texture.Width=(params.width+15)&~15;texture.Height=(params.height+15)&~15;
        texture.MipLevels=1;texture.ArraySize=1;texture.Format=params.full_chroma?DXGI_FORMAT_AYUV:DXGI_FORMAT_NV12;texture.SampleDesc.Count=1;texture.BindFlags=D3D11_BIND_RENDER_TARGET;
        ComPtr<ID3D11Texture2D> next_output;hr(device->CreateTexture2D(&texture,nullptr,&next_output));
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC view={};view.ViewDimension=D3D11_VPOV_DIMENSION_TEXTURE2D;
        ComPtr<ID3D11VideoProcessorOutputView> next_view;hr(video->CreateVideoProcessorOutputView(next_output.Get(),next_enum.Get(),&view,&next_view));
        enumeration=next_enum;processor=next;output=next_output;output_view=next_view;source_width=width;source_height=height;source_format=format;
    }
    Packet encode(ID3D11Texture2D *input,const RECT &crop,uint64_t pts,bool key,HANDLE capture_handle=nullptr) {
        using Clock=std::chrono::steady_clock;
        auto started=Clock::now();
        auto micros=[](auto a,auto b){return uint64_t(std::chrono::duration_cast<std::chrono::microseconds>(b-a).count());};
        D3D11_TEXTURE2D_DESC desc={};input->GetDesc(&desc);
        ComPtr<ID3D11Device> owner;input->GetDevice(&owner);
        // Probe by creating/opening a real shared resource and acquiring both
        // keyed mutexes. Driver/GPU pairs which cannot share fail explicitly and
        // the Rust wrapper records the CPU fallback. No unsynchronized copies.
        bool imported=owner.Get()!=device.Get();
        struct ConsumerLock { IDXGIKeyedMutex *mutex=nullptr; ~ConsumerLock(){if(mutex)mutex->ReleaseSync(0);} } lock;
        if(imported && capture_handle) {
            auto found=std::find_if(direct_capture.begin(),direct_capture.end(),[&](const auto &c){return c.source.Get()==input;});
            if(found==direct_capture.end()) {
                DirectCapture capture;capture.source=input;
                ComPtr<ID3D11Device1> target;hr(device.As(&target));
                hr(target->OpenSharedResource1(capture_handle,IID_PPV_ARGS(&capture.texture)));
                hr(capture.texture.As(&capture.mutex));
                if(direct_capture.size()==4)direct_capture.erase(direct_capture.begin());
                direct_capture.push_back(std::move(capture));found=direct_capture.end()-1;
            }
            if(found->mutex->AcquireSync(0,20)!=S_OK)throw std::runtime_error("Direct capture synchronization unavailable");
            lock.mutex=found->mutex.Get();input=found->texture.Get();
        } else if(imported) {
            D3D11_TEXTURE2D_DESC old={};if(shared_source)shared_source->GetDesc(&old);
            if(shared_source_device.Get()!=owner.Get() || old.Width!=desc.Width || old.Height!=desc.Height || old.Format!=desc.Format) {
                ComPtr<ID3D11Texture2D> source,destination;
                auto transfer=desc;transfer.Usage=D3D11_USAGE_DEFAULT;transfer.CPUAccessFlags=0;
                transfer.MiscFlags=D3D11_RESOURCE_MISC_SHARED_NTHANDLE|D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX;
                transfer.BindFlags=D3D11_BIND_SHADER_RESOURCE|D3D11_BIND_RENDER_TARGET;
                hr(owner->CreateTexture2D(&transfer,nullptr,&source));
                ComPtr<IDXGIResource1> resource;hr(source.As(&resource));HANDLE handle=nullptr;
                hr(resource->CreateSharedHandle(nullptr,DXGI_SHARED_RESOURCE_READ|DXGI_SHARED_RESOURCE_WRITE,nullptr,&handle));
                ComPtr<ID3D11Device1> target;HRESULT opened=device.As(&target);
                if(SUCCEEDED(opened))opened=target->OpenSharedResource1(handle,IID_PPV_ARGS(&destination));
                CloseHandle(handle);hr(opened);
                ComPtr<IDXGIKeyedMutex> producer,consumer;hr(source.As(&producer));hr(destination.As(&consumer));
                shared_source=source;shared_input=destination;shared_source_device=owner;producer_mutex=producer;consumer_mutex=consumer;
            }
            HRESULT acquired=producer_mutex->AcquireSync(0,20);
            if(acquired!=S_OK)throw std::runtime_error("Shared capture producer synchronization unavailable");
            struct ProducerLock {IDXGIKeyedMutex *mutex;~ProducerLock(){if(mutex)mutex->ReleaseSync(0);}} producer_lock{producer_mutex.Get()};
            ComPtr<ID3D11DeviceContext> source_context;owner->GetImmediateContext(&source_context);
            {ContextLock guard(source_context.Get());source_context->CopyResource(shared_source.Get(),input);source_context->Flush();}
            hr(producer_mutex->ReleaseSync(1));
            producer_lock.mutex=nullptr;
            acquired=consumer_mutex->AcquireSync(1,20);
            if(acquired!=S_OK){shared_source.Reset();shared_input.Reset();throw std::runtime_error("Shared capture consumer synchronization unavailable");}
            lock.mutex=consumer_mutex.Get();input=shared_input.Get();
        }
        if(crop.left<0||crop.top<0||crop.right<=crop.left||crop.bottom<=crop.top||crop.right>LONG(desc.Width)||crop.bottom>LONG(desc.Height))
            throw std::runtime_error("GPU crop outside source texture");
        auto transferred=Clock::now();
        {
            ContextLock guard(context.Get());
            input=color.convert(device.Get(),context.Get(),input,params.hdr!=0);
            if(params.hdr){
                output=hdr_pack.pack(device.Get(),context.Get(),input,crop,params.width,params.height,params.full_chroma!=0,packed_hdr444);
                context->Flush();
            } else {
            D3D11_TEXTURE2D_DESC converted={};input->GetDesc(&converted);
            prepare(converted.Width,converted.Height,converted.Format);
            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC view={};view.ViewDimension=D3D11_VPIV_DIMENSION_TEXTURE2D;
            ComPtr<ID3D11VideoProcessorInputView> input_view;hr(video->CreateVideoProcessorInputView(input,enumeration.Get(),&view,&input_view));
            RECT destination={0,0,LONG(params.width),LONG(params.height)};
            video_context->VideoProcessorSetStreamFrameFormat(processor.Get(),0,D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            video_context->VideoProcessorSetStreamAutoProcessingMode(processor.Get(),0,FALSE);
            video_context->VideoProcessorSetStreamSourceRect(processor.Get(),0,TRUE,&crop);
            video_context->VideoProcessorSetStreamDestRect(processor.Get(),0,TRUE,&destination);
            video_context->VideoProcessorSetOutputTargetRect(processor.Get(),TRUE,&destination);
            ComPtr<ID3D11VideoContext1> colors;
            hr(video_context.As(&colors));
            colors->VideoProcessorSetStreamColorSpace1(processor.Get(),0,DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            colors->VideoProcessorSetOutputColorSpace1(processor.Get(),DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            D3D11_VIDEO_PROCESSOR_STREAM stream={};stream.Enable=TRUE;stream.pInputSurface=input_view.Get();
            hr(video_context->VideoProcessorBlt(processor.Get(),output_view.Get(),0,1,&stream));
            context->Flush();
            }
        }
        // One in-flight surface. Each backend waits for its output (or closes
        // its session on failure) before this reusable texture can be written.
        auto transformed=Clock::now();
        auto result=backend->encode(output.Get(),pts,key);
        stages={micros(started,transferred),micros(transferred,transformed),micros(transformed,Clock::now())};
        return result;
    }
    Packet encode_cpu(const uint8_t *pixels,size_t length,uint64_t pts,bool key) {
        if(length<size_t(params.width)*params.height*4)throw std::runtime_error("BGRA input too short");
        {
            ContextLock guard(context.Get());
            if(!upload){D3D11_TEXTURE2D_DESC desc={};desc.Width=params.width;desc.Height=params.height;desc.MipLevels=1;desc.ArraySize=1;
                desc.Format=DXGI_FORMAT_B8G8R8A8_UNORM;desc.SampleDesc.Count=1;desc.BindFlags=D3D11_BIND_RENDER_TARGET|D3D11_BIND_SHADER_RESOURCE;
                hr(device->CreateTexture2D(&desc,nullptr,&upload));}
            context->UpdateSubresource(upload.Get(),0,nullptr,pixels,params.width*4,0);
        }
        return encode(upload.Get(),RECT{0,0,LONG(params.width),LONG(params.height)},pts,key);
    }
};
thread_local std::string last_error;
template<class F> int checked(F f){try{f();last_error.clear();return 0;}catch(const std::exception &e){last_error=e.what();return -1;}catch(...){last_error="Unknown native encoder error";return -1;}}
}
extern "C" {
const char *vnt_encoder_error(){return last_error.c_str();}
int vnt_encoder_create(void *device,const Params *params,int codec,void **out){*out=nullptr;return checked([&]{*out=new Encoder(static_cast<ID3D11Device *>(device),*params,codec);});}
int vnt_encoder_create_adapter(unsigned index,const Params *params,int codec,void **out){
    *out=nullptr;return checked([&]{
        ComPtr<IDXGIFactory1> factory;hr(CreateDXGIFactory1(IID_PPV_ARGS(&factory)));
        ComPtr<IDXGIAdapter1> adapter;hr(factory->EnumAdapters1(index,&adapter));
        DXGI_ADAPTER_DESC1 desc={};hr(adapter->GetDesc1(&desc));
        if(desc.Flags&DXGI_ADAPTER_FLAG_SOFTWARE)throw std::runtime_error("Software adapter");
        ComPtr<ID3D11Device> device;hr(D3D11CreateDevice(adapter.Get(),D3D_DRIVER_TYPE_UNKNOWN,nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT|D3D11_CREATE_DEVICE_VIDEO_SUPPORT,nullptr,0,D3D11_SDK_VERSION,&device,nullptr,nullptr));
        *out=new Encoder(device.Get(),*params,codec);
    });
}
unsigned vnt_encoder_adapter_count(){
    ComPtr<IDXGIFactory1> factory;if(FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory))))return 0;
    unsigned count=0;for(;count<32;++count){ComPtr<IDXGIAdapter1> adapter;if(FAILED(factory->EnumAdapters1(count,&adapter)))break;}return count;
}
void vnt_encoder_destroy(void *encoder){delete static_cast<Encoder *>(encoder);}
const char *vnt_encoder_name(void *encoder){return static_cast<Encoder *>(encoder)->name.c_str();}
int vnt_encoder_is_vbr(void *encoder){return static_cast<Encoder *>(encoder)->backend->variable_bitrate();}
const char *vnt_encoder_identity(void *encoder){return static_cast<Encoder *>(encoder)->identity.c_str();}
void vnt_encoder_stages(void *encoder,EncodeStages *stages){*stages=static_cast<Encoder *>(encoder)->stages;}
void *vnt_encoder_device(void *encoder){return static_cast<Encoder *>(encoder)->device.Get();}
void *vnt_texture_device(void *texture){ComPtr<ID3D11Device> device;static_cast<ID3D11Texture2D *>(texture)->GetDevice(&device);return device.Get();}
int vnt_encoder_bitrate(void *encoder,uint32_t kbps,uint32_t peak_kbps){int applied=1;int status=checked([&]{auto e=static_cast<Encoder *>(encoder);if(e->backend->bitrate(kbps,peak_kbps)){e->params.kbps=kbps;e->params.peak_kbps=peak_kbps;applied=0;}});return status<0?status:applied;}
int vnt_encoder_encode(void *encoder,void *texture,void *capture_handle,const uint32_t *crop,const uint8_t *pixels,size_t size,uint64_t pts,int key,const uint8_t **data,size_t *length,uint64_t *out_pts,int *out_key){
    return checked([&]{auto e=static_cast<Encoder *>(encoder);
        e->packet=texture?e->encode(static_cast<ID3D11Texture2D *>(texture),RECT{LONG(crop[0]),LONG(crop[1]),LONG(crop[0]+crop[2]),LONG(crop[1]+crop[3])},pts,key!=0,capture_handle):e->encode_cpu(pixels,size,pts,key!=0);
        *data=e->packet.bytes.data();*length=e->packet.bytes.size();*out_pts=e->packet.pts;*out_key=e->packet.key?1:0;
    });
}
}
