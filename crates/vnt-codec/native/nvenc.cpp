#include "encoder.hpp"
#include <ffnvcodec/nvEncodeAPI.h>
#include "cuda_input.hpp"
namespace {
void check(NVENCSTATUS result,const char *op){if(result!=NV_ENC_SUCCESS)throw std::runtime_error(std::string(op)+": "+std::to_string(result));}
struct Nv:Backend {
    HMODULE dll=nullptr;NV_ENCODE_API_FUNCTION_LIST api={};void *session=nullptr;
    NV_ENC_INITIALIZE_PARAMS init={};NV_ENC_CONFIG config={};
    NV_ENC_OUTPUT_PTR bitstream=nullptr;NV_ENC_REGISTERED_PTR registered=nullptr;
    ComPtr<ID3D11Texture2D> input;
    std::unique_ptr<CudaInput> cuda;
    NV_ENC_BUFFER_FORMAT input_format=NV_ENC_BUFFER_FORMAT_NV12;
    explicit Nv(ID3D11Device *device,const Params &p,int codec) {
        try {
            if(p.hdr && p.full_chroma)cuda=std::make_unique<CudaInput>(device);
            CudaInput::Scope active(cuda.get());
            dll=LoadLibraryExW(L"nvEncodeAPI64.dll",nullptr,LOAD_LIBRARY_SEARCH_SYSTEM32);
            if(!dll)throw std::runtime_error("NVENC driver runtime unavailable");
            auto create=reinterpret_cast<decltype(&NvEncodeAPICreateInstance)>(GetProcAddress(dll,"NvEncodeAPICreateInstance"));
            if(!create)throw std::runtime_error("NVENC API unavailable");
            api.version=NV_ENCODE_API_FUNCTION_LIST_VER;check(create(&api),"NVENC function table");
            NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open={};open.version=NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;open.apiVersion=NVENCAPI_VERSION;
            open.deviceType=cuda?NV_ENC_DEVICE_TYPE_CUDA:NV_ENC_DEVICE_TYPE_DIRECTX;open.device=cuda?static_cast<void *>(cuda->context):static_cast<void *>(device);
            check(api.nvEncOpenEncodeSessionEx(&open,&session),"NVENC open");
            init.version=NV_ENC_INITIALIZE_PARAMS_VER;init.encodeGUID=codec==1?NV_ENC_CODEC_H264_GUID:codec==2?NV_ENC_CODEC_HEVC_GUID:NV_ENC_CODEC_AV1_GUID;
            init.presetGUID=p.quality==0?NV_ENC_PRESET_P1_GUID:NV_ENC_PRESET_P3_GUID;init.tuningInfo=NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
            NV_ENC_PRESET_CONFIG preset={};preset.version=NV_ENC_PRESET_CONFIG_VER;preset.presetCfg.version=NV_ENC_CONFIG_VER;
            check(api.nvEncGetEncodePresetConfigEx(session,init.encodeGUID,init.presetGUID,init.tuningInfo,&preset),"NVENC preset");
            config=preset.presetCfg;config.version=NV_ENC_CONFIG_VER;
            if(p.full_chroma){
                if(codec!=2)throw std::runtime_error("4:4:4 requires HEVC");
                NV_ENC_CAPS_PARAM caps={};caps.version=NV_ENC_CAPS_PARAM_VER;caps.capsToQuery=NV_ENC_CAPS_SUPPORT_YUV444_ENCODE;int supported=0;
                check(api.nvEncGetEncodeCaps(session,init.encodeGUID,&caps,&supported),"NVENC 4:4:4 capability");
                if(!supported)throw std::runtime_error("NVENC HEVC 4:4:4 unavailable");
                input_format=p.hdr?NV_ENC_BUFFER_FORMAT_YUV444_10BIT:NV_ENC_BUFFER_FORMAT_AYUV;
                uint32_t count=0;
                check(api.nvEncGetInputFormatCount(session,init.encodeGUID,&count),"NVENC input formats");
                std::vector<NV_ENC_BUFFER_FORMAT> formats(count);
                check(api.nvEncGetInputFormats(session,init.encodeGUID,formats.data(),count,&count),"NVENC input formats");
                if(std::find(formats.begin(),formats.end(),input_format)==formats.end())throw std::runtime_error("NVENC AYUV input unavailable");
                config.profileGUID=NV_ENC_HEVC_PROFILE_FREXT_GUID;
                config.encodeCodecConfig.hevcConfig.chromaFormatIDC=3;
            }

            if(p.hdr){
                if(codec!=2)throw std::runtime_error("NVENC HDR requires HEVC Main10");
                NV_ENC_CAPS_PARAM caps={};caps.version=NV_ENC_CAPS_PARAM_VER;caps.capsToQuery=NV_ENC_CAPS_SUPPORT_10BIT_ENCODE;int supported=0;
                check(api.nvEncGetEncodeCaps(session,init.encodeGUID,&caps,&supported),"NVENC 10-bit capability");
                if(!supported)throw std::runtime_error("NVENC 10-bit unavailable");
                input_format=p.full_chroma?NV_ENC_BUFFER_FORMAT_YUV444_10BIT:NV_ENC_BUFFER_FORMAT_YUV420_10BIT;
                uint32_t count=0;check(api.nvEncGetInputFormatCount(session,init.encodeGUID,&count),"NVENC HDR input formats");
                std::vector<NV_ENC_BUFFER_FORMAT> formats(count);check(api.nvEncGetInputFormats(session,init.encodeGUID,formats.data(),count,&count),"NVENC HDR input formats");
                if(std::find(formats.begin(),formats.end(),input_format)==formats.end())throw std::runtime_error("NVENC P010 input unavailable");
                config.profileGUID=p.full_chroma?NV_ENC_HEVC_PROFILE_FREXT_GUID:NV_ENC_HEVC_PROFILE_MAIN10_GUID;
                auto &c=config.encodeCodecConfig.hevcConfig;c.chromaFormatIDC=p.full_chroma?3:1;c.inputBitDepth=NV_ENC_BIT_DEPTH_10;c.outputBitDepth=NV_ENC_BIT_DEPTH_10;
            }
            config.gopLength=p.gop;config.frameIntervalP=1;
            config.rcParams.rateControlMode=NV_ENC_PARAMS_RC_CBR;config.rcParams.averageBitRate=p.kbps*1000;config.rcParams.maxBitRate=p.kbps*1000;
            config.rcParams.vbvBufferSize=std::max(1u,p.kbps*1000/p.fps);config.rcParams.vbvInitialDelay=config.rcParams.vbvBufferSize;
            config.rcParams.enableLookahead=0;config.rcParams.zeroReorderDelay=1;config.rcParams.multiPass=NV_ENC_MULTI_PASS_DISABLED;
            if(codec==1){auto &c=config.encodeCodecConfig.h264Config;c.idrPeriod=p.gop;c.repeatSPSPPS=1;c.maxNumRefFrames=1;c.h264VUIParameters.colourDescriptionPresentFlag=1;c.h264VUIParameters.colourPrimaries=NV_ENC_VUI_COLOR_PRIMARIES_BT709;c.h264VUIParameters.transferCharacteristics=NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;c.h264VUIParameters.colourMatrix=NV_ENC_VUI_MATRIX_COEFFS_BT709;c.h264VUIParameters.videoFullRangeFlag=0;}
            if(codec==2){auto &c=config.encodeCodecConfig.hevcConfig;c.idrPeriod=p.gop;c.repeatSPSPPS=1;c.maxNumRefFramesInDPB=1;c.hevcVUIParameters.colourDescriptionPresentFlag=1;c.hevcVUIParameters.colourPrimaries=NV_ENC_VUI_COLOR_PRIMARIES_BT709;c.hevcVUIParameters.transferCharacteristics=NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;c.hevcVUIParameters.colourMatrix=NV_ENC_VUI_MATRIX_COEFFS_BT709;c.hevcVUIParameters.videoFullRangeFlag=0;}
            if(p.hdr){auto &v=config.encodeCodecConfig.hevcConfig.hevcVUIParameters;
                v.colourPrimaries=static_cast<NV_ENC_VUI_COLOR_PRIMARIES>(9);v.transferCharacteristics=static_cast<NV_ENC_VUI_TRANSFER_CHARACTERISTIC>(16);v.colourMatrix=static_cast<NV_ENC_VUI_MATRIX_COEFFS>(9);}
            if(codec==3){auto &c=config.encodeCodecConfig.av1Config;c.idrPeriod=p.gop;c.repeatSeqHdr=1;c.colorPrimaries=NV_ENC_VUI_COLOR_PRIMARIES_BT709;c.transferCharacteristics=NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;c.matrixCoefficients=NV_ENC_VUI_MATRIX_COEFFS_BT709;c.colorRange=0;}
            init.encodeWidth=init.darWidth=p.width;init.encodeHeight=init.darHeight=p.height;init.maxEncodeWidth=p.width;init.maxEncodeHeight=p.height;
            init.frameRateNum=p.fps;init.frameRateDen=1;init.enablePTD=1;init.enableEncodeAsync=0;init.encodeConfig=&config;
            check(api.nvEncInitializeEncoder(session,&init),"NVENC initialize");
            NV_ENC_CREATE_BITSTREAM_BUFFER output={};output.version=NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
            check(api.nvEncCreateBitstreamBuffer(session,&output),"NVENC bitstream buffer");bitstream=output.bitstreamBuffer;
        }catch(...){close();throw;}
    }
    void close(){CUcontext previous=nullptr;bool active=cuda && cuda->push(cuda->context)==CUDA_SUCCESS;if(session){if(registered)api.nvEncUnregisterResource(session,registered);if(bitstream)api.nvEncDestroyBitstreamBuffer(session,bitstream);api.nvEncDestroyEncoder(session);session=nullptr;}if(active)cuda->pop(&previous);if(dll){FreeLibrary(dll);dll=nullptr;}}
    ~Nv(){close();}
    bool bitrate(uint32_t kbps,uint32_t) override {
        if(kbps*1000==config.rcParams.averageBitRate)return true;
        CudaInput::Scope active(cuda.get());
        auto next=config;next.rcParams.averageBitRate=next.rcParams.maxBitRate=kbps*1000;next.rcParams.vbvBufferSize=kbps*1000/init.frameRateNum;next.rcParams.vbvInitialDelay=next.rcParams.vbvBufferSize;
        NV_ENC_RECONFIGURE_PARAMS change={};change.version=NV_ENC_RECONFIGURE_PARAMS_VER;change.reInitEncodeParams=init;change.reInitEncodeParams.encodeConfig=&next;
        if(api.nvEncReconfigureEncoder(session,&change)!=NV_ENC_SUCCESS)return false;
        config=next;return true;
    }
    Packet encode(ID3D11Texture2D *texture,uint64_t pts,bool key) override {
        CudaInput::Scope active(cuda.get());
        if(cuda)cuda->upload(texture,init.encodeWidth,init.encodeHeight);
        if(input.Get()!=texture){
            if(registered){check(api.nvEncUnregisterResource(session,registered),"NVENC unregister");registered=nullptr;}
            NV_ENC_REGISTER_RESOURCE reg={};reg.version=NV_ENC_REGISTER_RESOURCE_VER;reg.resourceType=cuda?NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR:NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
            reg.resourceToRegister=cuda?reinterpret_cast<void *>(cuda->memory):static_cast<void *>(texture);reg.pitch=cuda?static_cast<uint32_t>(cuda->pitch):0;reg.width=init.encodeWidth;reg.height=init.encodeHeight;reg.bufferFormat=input_format;reg.bufferUsage=NV_ENC_INPUT_IMAGE;
            check(api.nvEncRegisterResource(session,&reg),"NVENC register input");registered=reg.registeredResource;input=texture;
        }
        NV_ENC_MAP_INPUT_RESOURCE map={};map.version=NV_ENC_MAP_INPUT_RESOURCE_VER;map.registeredResource=registered;
        check(api.nvEncMapInputResource(session,&map),"NVENC map");
        bool locked=false;
        try {
            NV_ENC_PIC_PARAMS pic={};pic.version=NV_ENC_PIC_PARAMS_VER;pic.inputBuffer=map.mappedResource;pic.bufferFmt=map.mappedBufferFmt;
            pic.inputWidth=init.encodeWidth;pic.inputHeight=init.encodeHeight;pic.outputBitstream=bitstream;pic.pictureStruct=NV_ENC_PIC_STRUCT_FRAME;pic.inputTimeStamp=pts;
            if(key)pic.encodePicFlags=NV_ENC_PIC_FLAG_FORCEIDR|NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
            check(api.nvEncEncodePicture(session,&pic),"NVENC submit");
            NV_ENC_LOCK_BITSTREAM lock={};lock.version=NV_ENC_LOCK_BITSTREAM_VER;lock.outputBitstream=bitstream;
            check(api.nvEncLockBitstream(session,&lock),"NVENC output");
            locked=true;
            Packet out;out.pts=lock.outputTimeStamp;out.key=lock.pictureType==NV_ENC_PIC_TYPE_IDR||lock.pictureType==NV_ENC_PIC_TYPE_I;
            if(lock.bitstreamSizeInBytes>8*1024*1024)throw std::runtime_error("NVENC packet exceeds bound");
            out.bytes.assign(static_cast<uint8_t *>(lock.bitstreamBufferPtr),static_cast<uint8_t *>(lock.bitstreamBufferPtr)+lock.bitstreamSizeInBytes);
            api.nvEncUnlockBitstream(session,bitstream);api.nvEncUnmapInputResource(session,map.mappedResource);return out;
        }catch(...){if(locked)api.nvEncUnlockBitstream(session,bitstream);api.nvEncUnmapInputResource(session,map.mappedResource);throw;}
    }
};
}
std::unique_ptr<Backend> nvenc(ID3D11Device *device,const Params &p,int codec){return std::make_unique<Nv>(device,p,codec);}
