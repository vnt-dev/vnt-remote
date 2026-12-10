#include "encoder.hpp"
#include <amf/core/Factory.h>
#include <amf/core/Buffer.h>
#include <amf/core/Version.h>
#include <amf/components/VideoEncoderVCE.h>
#include <amf/components/VideoEncoderHEVC.h>
#include <amf/components/VideoEncoderAV1.h>
namespace {
void check(AMF_RESULT r,const char *op){if(r!=AMF_OK)throw std::runtime_error(std::string(op)+": "+std::to_string(r));}
struct Amf:Backend {
    HMODULE dll=nullptr;amf::AMFContextPtr context;amf::AMFComponentPtr encoder;
    int codec;Params params;
    const wchar_t *property(const wchar_t *h264,const wchar_t *hevc,const wchar_t *av1)const{return codec==1?h264:codec==2?hevc:av1;}
    const wchar_t *rate()const{return property(AMF_VIDEO_ENCODER_TARGET_BITRATE,AMF_VIDEO_ENCODER_HEVC_TARGET_BITRATE,AMF_VIDEO_ENCODER_AV1_TARGET_BITRATE);}
    explicit Amf(ID3D11Device *device,const Params &p,int c):codec(c),params(p) {
        try {
            if(p.hdr && (c!=2 || p.full_chroma))throw std::runtime_error("AMF HDR requires HEVC Main10");
            dll=LoadLibraryExW(AMF_DLL_NAME,nullptr,LOAD_LIBRARY_SEARCH_SYSTEM32);if(!dll)throw std::runtime_error("AMF driver runtime unavailable");
            auto init=reinterpret_cast<AMFInit_Fn>(GetProcAddress(dll,AMF_INIT_FUNCTION_NAME));if(!init)throw std::runtime_error("AMF entry unavailable");
            amf::AMFFactory *factory=nullptr;check(init(AMF_FULL_VERSION,&factory),"AMF factory");check(factory->CreateContext(&context),"AMF context");
            check(context->InitDX11(device,amf::AMF_DX11_1),"AMF D3D11");
            check(factory->CreateComponent(context,property(AMFVideoEncoderVCE_AVC,AMFVideoEncoder_HEVC,AMFVideoEncoder_AV1),&encoder),"AMF encoder");
            auto set=[&](const wchar_t *key,amf_int64 value){check(encoder->SetProperty(key,value),"AMF parameter");};
            set(property(AMF_VIDEO_ENCODER_USAGE,AMF_VIDEO_ENCODER_HEVC_USAGE,AMF_VIDEO_ENCODER_AV1_USAGE),codec==3?AMF_VIDEO_ENCODER_AV1_USAGE_ULTRA_LOW_LATENCY:AMF_VIDEO_ENCODER_USAGE_ULTRA_LOW_LATENCY);
            set(property(AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD,AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD,AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD),codec==1?AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_CBR:codec==2?AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_CBR:AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_CBR);
            set(property(AMF_VIDEO_ENCODER_QUALITY_PRESET,AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET,AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET),
                codec==1?(p.quality==0?AMF_VIDEO_ENCODER_QUALITY_PRESET_SPEED:AMF_VIDEO_ENCODER_QUALITY_PRESET_BALANCED):
                codec==2?(p.quality==0?AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_SPEED:AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_BALANCED):
                (p.quality==0?AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_SPEED:AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_BALANCED));
            if(codec!=3)check(encoder->SetProperty(codec==1?AMF_VIDEO_ENCODER_LOWLATENCY_MODE:AMF_VIDEO_ENCODER_HEVC_LOWLATENCY_MODE,true),"AMF low latency");
            set(property(AMF_VIDEO_ENCODER_OUTPUT_COLOR_PROFILE,AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PROFILE,AMF_VIDEO_ENCODER_AV1_OUTPUT_COLOR_PROFILE),1);
            set(property(AMF_VIDEO_ENCODER_OUTPUT_COLOR_PRIMARIES,AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PRIMARIES,AMF_VIDEO_ENCODER_AV1_OUTPUT_COLOR_PRIMARIES),1);
            set(property(AMF_VIDEO_ENCODER_OUTPUT_TRANSFER_CHARACTERISTIC,AMF_VIDEO_ENCODER_HEVC_OUTPUT_TRANSFER_CHARACTERISTIC,AMF_VIDEO_ENCODER_AV1_OUTPUT_TRANSFER_CHARACTERISTIC),1);
            if(p.hdr){
                set(AMF_VIDEO_ENCODER_HEVC_PROFILE,AMF_VIDEO_ENCODER_HEVC_PROFILE_MAIN_10);
                set(AMF_VIDEO_ENCODER_HEVC_COLOR_BIT_DEPTH,10);
                set(AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PROFILE,AMF_VIDEO_CONVERTER_COLOR_PROFILE_2020);
                set(AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PRIMARIES,9);
                set(AMF_VIDEO_ENCODER_HEVC_OUTPUT_TRANSFER_CHARACTERISTIC,16);
            }
            set(rate(),amf_int64(p.kbps)*1000);
            set(property(AMF_VIDEO_ENCODER_VBV_BUFFER_SIZE,AMF_VIDEO_ENCODER_HEVC_VBV_BUFFER_SIZE,AMF_VIDEO_ENCODER_AV1_VBV_BUFFER_SIZE),amf_int64(p.kbps)*1000/p.fps);
            check(encoder->SetProperty(property(AMF_VIDEO_ENCODER_FRAMESIZE,AMF_VIDEO_ENCODER_HEVC_FRAMESIZE,AMF_VIDEO_ENCODER_AV1_FRAMESIZE),AMFConstructSize(p.width,p.height)),"AMF frame size");
            check(encoder->SetProperty(property(AMF_VIDEO_ENCODER_FRAMERATE,AMF_VIDEO_ENCODER_HEVC_FRAMERATE,AMF_VIDEO_ENCODER_AV1_FRAMERATE),AMFConstructRate(p.fps,1)),"AMF frame rate");
            if(codec==1)set(AMF_VIDEO_ENCODER_B_PIC_PATTERN,0);
            set(property(AMF_VIDEO_ENCODER_IDR_PERIOD,AMF_VIDEO_ENCODER_HEVC_GOP_SIZE,AMF_VIDEO_ENCODER_AV1_GOP_SIZE),p.gop);
            check(encoder->Init(p.hdr?amf::AMF_SURFACE_P010:amf::AMF_SURFACE_NV12,p.width,p.height),"AMF initialize");
        }catch(...){close();throw;}
    }
    void close(){if(encoder){encoder->Terminate();encoder=nullptr;}if(context){context->Terminate();context=nullptr;}if(dll){FreeLibrary(dll);dll=nullptr;}}
    ~Amf(){close();}
    bool bitrate(uint32_t kbps,uint32_t)override{
        if(kbps==params.kbps)return true;
        if(encoder->SetProperty(rate(),amf_int64(kbps)*1000)!=AMF_OK)return false;
        amf_int64 applied=0;if(encoder->GetProperty(rate(),&applied)!=AMF_OK || applied!=amf_int64(kbps)*1000){encoder->SetProperty(rate(),amf_int64(params.kbps)*1000);return false;}
        params.kbps=kbps;return true;
    }
    Packet encode(ID3D11Texture2D *texture,uint64_t pts,bool key)override{
        amf::AMFSurfacePtr surface;check(context->CreateSurfaceFromDX11Native(texture,&surface,nullptr),"AMF import NV12");surface->SetPts(pts*10000);
        if(key){
            check(surface->SetProperty(property(AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE,AMF_VIDEO_ENCODER_HEVC_FORCE_PICTURE_TYPE,AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE),amf_int64(codec==3?AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE_KEY:AMF_VIDEO_ENCODER_PICTURE_TYPE_IDR)),"AMF keyframe");
            if(codec==1){check(surface->SetProperty(AMF_VIDEO_ENCODER_INSERT_SPS,true),"AMF SPS");check(surface->SetProperty(AMF_VIDEO_ENCODER_INSERT_PPS,true),"AMF PPS");}
            if(codec==2)check(surface->SetProperty(AMF_VIDEO_ENCODER_HEVC_INSERT_HEADER,true),"AMF headers");
            if(codec==3)check(surface->SetProperty(AMF_VIDEO_ENCODER_AV1_FORCE_INSERT_SEQUENCE_HEADER,true),"AMF headers");
        }
        try {
        check(encoder->SubmitInput(surface),"AMF submit");
        auto deadline=std::chrono::steady_clock::now()+std::chrono::seconds(1);
        for(;;){
            amf::AMFDataPtr data;auto result=encoder->QueryOutput(&data);
            if(result!=AMF_OK && result!=AMF_REPEAT)check(result,"AMF output");
            if(data){amf::AMFBufferPtr buffer(data);if(!buffer || buffer->GetSize()>8*1024*1024)throw std::runtime_error("AMF invalid output");
                Packet out;out.pts=data->GetPts()/10000;amf_int64 type=-1;
                check(data->GetProperty(property(AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE,AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE,AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE),&type),"AMF frame type");
                out.key=type==0;auto bytes=static_cast<uint8_t *>(buffer->GetNative());out.bytes.assign(bytes,bytes+buffer->GetSize());return out;}
            if(std::chrono::steady_clock::now()>=deadline)throw std::runtime_error("AMF output deadline exceeded");std::this_thread::sleep_for(std::chrono::milliseconds(1));
        }
        }catch(...){close();throw;}
    }
};
}
std::unique_ptr<Backend> amf_encoder(ID3D11Device *device,const Params &p,int codec){return std::make_unique<Amf>(device,p,codec);}
