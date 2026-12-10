#include "encoder.hpp"
#include <vpl/mfxdispatcher.h>
#include <vpl/mfxvideo.h>
namespace {
void check(mfxStatus status,const char *operation) {if(status<0)throw std::runtime_error(std::string(operation)+": "+std::to_string(status));}
bool vbr_eligible(const Params &p,int codec) {
    return codec==2 && !p.hdr && !p.full_chroma && p.fps<=30
        && uint64_t(p.width)*p.height<=1920*1080 && p.peak_kbps>p.kbps;
}
struct Surface {
    ComPtr<ID3D11Texture2D> texture,staging;
    ComPtr<ID3D11DeviceContext> context;
    D3D11_MAPPED_SUBRESOURCE mapped={};
};
struct Allocator {
    ComPtr<ID3D11Device> device;
    mfxFrameAllocator callbacks={};
    explicit Allocator(ID3D11Device *d):device(d) {
        callbacks.pthis=this;callbacks.Alloc=alloc;callbacks.Free=release;callbacks.Lock=lock;callbacks.Unlock=unlock;callbacks.GetHDL=handle;
    }
    static mfxStatus MFX_CDECL alloc(mfxHDL opaque,mfxFrameAllocRequest *request,mfxFrameAllocResponse *response) {
        auto self=static_cast<Allocator *>(opaque);
        if((request->Info.FourCC!=MFX_FOURCC_NV12 && request->Info.FourCC!=MFX_FOURCC_P010 && request->Info.FourCC!=MFX_FOURCC_Y410) || request->NumFrameSuggested>128)return MFX_ERR_UNSUPPORTED;
        *response={};
        try {
            response->mids=new mfxMemId[request->NumFrameSuggested]{};
            response->AllocId=request->AllocId;
            for(unsigned i=0;i<request->NumFrameSuggested;++i) {
                auto surface=std::make_unique<Surface>();
                D3D11_TEXTURE2D_DESC desc={};desc.Width=request->Info.Width;desc.Height=request->Info.Height;desc.MipLevels=1;desc.ArraySize=1;desc.Format=request->Info.FourCC==MFX_FOURCC_Y410?DXGI_FORMAT_Y410:request->Info.FourCC==MFX_FOURCC_P010?DXGI_FORMAT_P010:DXGI_FORMAT_NV12;desc.SampleDesc.Count=1;
                desc.BindFlags=D3D11_BIND_DECODER;
                hr(self->device->CreateTexture2D(&desc,nullptr,&surface->texture));
                self->device->GetImmediateContext(&surface->context);
                response->mids[i]=surface.release(); ++response->NumFrameActual;
            }
            return MFX_ERR_NONE;
        }catch(...){release(opaque,response);return MFX_ERR_MEMORY_ALLOC;}
    }
    static mfxStatus MFX_CDECL release(mfxHDL,mfxFrameAllocResponse *r) {
        if(r){for(unsigned i=0;i<r->NumFrameActual;++i)delete static_cast<Surface *>(r->mids[i]);delete[] r->mids;*r={};}return MFX_ERR_NONE;
    }
    static mfxStatus MFX_CDECL handle(mfxHDL,mfxMemId mid,mfxHDL *out) {
        if(!mid||!out)return MFX_ERR_NULL_PTR;
        auto pair=reinterpret_cast<mfxHDLPair *>(out);
        pair->first=static_cast<Surface *>(mid)->texture.Get();pair->second=nullptr;
        return MFX_ERR_NONE;
    }
    static mfxStatus MFX_CDECL lock(mfxHDL,mfxMemId mid,mfxFrameData *out) {
        if(!mid||!out)return MFX_ERR_NULL_PTR;
        auto s=static_cast<Surface *>(mid);
        try {
            D3D11_TEXTURE2D_DESC d={};s->texture->GetDesc(&d);
            if(!s->staging){ComPtr<ID3D11Device> device;s->texture->GetDevice(&device);d.Usage=D3D11_USAGE_STAGING;d.BindFlags=0;d.MiscFlags=0;d.CPUAccessFlags=D3D11_CPU_ACCESS_READ|D3D11_CPU_ACCESS_WRITE;hr(device->CreateTexture2D(&d,nullptr,&s->staging));}
            s->context->CopyResource(s->staging.Get(),s->texture.Get());
            hr(s->context->Map(s->staging.Get(),0,D3D11_MAP_READ_WRITE,0,&s->mapped));
            out->PitchLow=mfxU16(s->mapped.RowPitch);out->PitchHigh=mfxU16(s->mapped.RowPitch>>16);
            if(d.Format==DXGI_FORMAT_Y410)out->Y410=static_cast<mfxY410 *>(s->mapped.pData);
            else {out->Y=static_cast<mfxU8 *>(s->mapped.pData);out->UV=out->Y+s->mapped.RowPitch*d.Height;}
            return MFX_ERR_NONE;
        }catch(...){return MFX_ERR_LOCK_MEMORY;}
    }
    static mfxStatus MFX_CDECL unlock(mfxHDL,mfxMemId mid,mfxFrameData *out) {
        if(!mid)return MFX_ERR_NULL_PTR;auto s=static_cast<Surface *>(mid);
        if(s->mapped.pData){s->context->Unmap(s->staging.Get(),0);s->context->CopyResource(s->texture.Get(),s->staging.Get());s->mapped={};}
        if(out){out->Y=nullptr;out->UV=nullptr;out->Pitch=0;}return MFX_ERR_NONE;
    }
};
struct Qsv:Backend {
    mfxLoader loader=nullptr;mfxSession session=nullptr;
    Allocator allocator;
    mfxVideoParam params={};mfxExtCodingOption option={};mfxExtCodingOption2 option2={};mfxExtVideoSignalInfo signal={};
    mfxExtBuffer *extensions[3]={};
    std::vector<uint8_t> output;
    const bool vbr_supported_profile;
    const bool vbr_rejected;
    explicit Qsv(ID3D11Device *device,const Params &p,int codec,bool use_vbr)
        :allocator(device),output(8*1024*1024),
         vbr_supported_profile(codec==2 && !p.hdr && !p.full_chroma && p.fps<=30 && uint64_t(p.width)*p.height<=1920*1080),
         vbr_rejected(vbr_eligible(p,codec) && !use_vbr) {
        try {
            loader=MFXLoad();if(!loader)throw std::runtime_error("VPL dispatcher unavailable");
            auto filter=[&](const char *key,mfxU32 value){auto c=MFXCreateConfig(loader);mfxVariant v={};v.Type=MFX_VARIANT_TYPE_U32;v.Data.U32=value;check(MFXSetConfigFilterProperty(c,reinterpret_cast<const mfxU8 *>(key),v),key);};
            filter("mfxImplDescription.Impl",MFX_IMPL_TYPE_HARDWARE);
            filter("mfxImplDescription.AccelerationMode",MFX_ACCEL_MODE_VIA_D3D11);
            ComPtr<IDXGIDevice> dxgi;hr(device->QueryInterface(IID_PPV_ARGS(&dxgi)));
            ComPtr<IDXGIAdapter> selected;hr(dxgi->GetAdapter(&selected));DXGI_ADAPTER_DESC selected_desc={};hr(selected->GetDesc(&selected_desc));
            ComPtr<IDXGIFactory1> factory;hr(CreateDXGIFactory1(IID_PPV_ARGS(&factory)));
            bool matched=false;
            for(UINT index=0;;++index) {
                ComPtr<IDXGIAdapter1> adapter;if(factory->EnumAdapters1(index,&adapter)==DXGI_ERROR_NOT_FOUND)break;
                DXGI_ADAPTER_DESC1 desc={};hr(adapter->GetDesc1(&desc));
                if(desc.AdapterLuid.HighPart==selected_desc.AdapterLuid.HighPart && desc.AdapterLuid.LowPart==selected_desc.AdapterLuid.LowPart) {
                    filter("DXGIAdapterIndex",index);matched=true;break;
                }
            }
            if(!matched)throw std::runtime_error("Capture adapter is absent from DXGI enumeration");
            // No API 2.x minimum: UHD 630 uses the Media SDK runtime via VPL.
            check(MFXCreateSession(loader,0,&session),"VPL create hardware session");
            check(MFXVideoCORE_SetHandle(session,MFX_HANDLE_D3D11_DEVICE,device),"QSV D3D11 device");
            check(MFXVideoCORE_SetFrameAllocator(session,&allocator.callbacks),"QSV allocator");
            params.AsyncDepth=1;params.IOPattern=MFX_IOPATTERN_IN_VIDEO_MEMORY;
            params.mfx.CodecId=codec==1?MFX_CODEC_AVC:codec==2?MFX_CODEC_HEVC:MFX_CODEC_AV1;
            params.mfx.TargetUsage=p.quality==0?MFX_TARGETUSAGE_BEST_SPEED:MFX_TARGETUSAGE_BALANCED;
            const auto mode=use_vbr?MFX_RATECONTROL_VBR:MFX_RATECONTROL_CBR;
            params.mfx.RateControlMethod=mode;
            set_rate(params,p.kbps,use_vbr?p.peak_kbps:p.kbps,p.fps,use_vbr);
            const auto requested_target=effective_kbps(params,params.mfx.TargetKbps);
            params.mfx.GopPicSize=mfxU16(p.gop);
            params.mfx.GopRefDist=1;params.mfx.NumRefFrame=1;params.mfx.IdrInterval=0;
            params.mfx.GopOptFlag=MFX_GOP_STRICT;
            auto &f=params.mfx.FrameInfo;f.FourCC=p.full_chroma?MFX_FOURCC_Y410:p.hdr?MFX_FOURCC_P010:MFX_FOURCC_NV12;f.BitDepthLuma=f.BitDepthChroma=p.hdr?10:8;f.Shift=p.hdr && !p.full_chroma?1:0;
            if(p.hdr) {if(codec!=2)throw std::runtime_error("HDR requires HEVC");params.mfx.CodecProfile=p.full_chroma?MFX_PROFILE_HEVC_REXT:MFX_PROFILE_HEVC_MAIN10;}f.ChromaFormat=p.full_chroma?MFX_CHROMAFORMAT_YUV444:MFX_CHROMAFORMAT_YUV420;f.PicStruct=MFX_PICSTRUCT_PROGRESSIVE;
            f.Width=mfxU16((p.width+15)&~15);f.Height=mfxU16((p.height+15)&~15);f.CropW=mfxU16(p.width);f.CropH=mfxU16(p.height);f.FrameRateExtN=p.fps;f.FrameRateExtD=1;
            option.Header={MFX_EXTBUFF_CODING_OPTION,sizeof(option)};option.CAVLC=MFX_CODINGOPTION_OFF;option.MaxDecFrameBuffering=1;
            // Allow rate adaptation without changing the advertised HRD.
            // Legacy HEVC CBR can reset only with HRD off and a fresh IDR.
            option.NalHrdConformance=MFX_CODINGOPTION_OFF;
            option.VuiNalHrdParameters=MFX_CODINGOPTION_OFF;
            option2.Header={MFX_EXTBUFF_CODING_OPTION2,sizeof(option2)};option2.LookAheadDepth=0;option2.ExtBRC=MFX_CODINGOPTION_OFF;
            if(use_vbr)option2.MBBRC=MFX_CODINGOPTION_ON;
            option2.AdaptiveI=MFX_CODINGOPTION_OFF;
            signal.Header={MFX_EXTBUFF_VIDEO_SIGNAL_INFO,sizeof(signal)};signal.ColourDescriptionPresent=1;signal.ColourPrimaries=p.hdr?9:1;signal.TransferCharacteristics=p.hdr?16:1;signal.MatrixCoefficients=p.hdr?9:1;signal.VideoFullRange=0;
            extensions[0]=&option.Header;extensions[1]=&option2.Header;extensions[2]=&signal.Header;params.ExtParam=extensions;params.NumExtParam=3;
            if(p.full_chroma && !p.hdr)throw std::runtime_error("QSV 8-bit 4:4:4 input is not implemented");
            auto requested=params.mfx.FrameInfo;
            check(MFXVideoENCODE_Query(session,&params,&params),"QSV format query");
            if(params.mfx.FrameInfo.FourCC!=requested.FourCC || params.mfx.FrameInfo.ChromaFormat!=requested.ChromaFormat || params.mfx.FrameInfo.BitDepthLuma!=requested.BitDepthLuma || params.mfx.FrameInfo.BitDepthChroma!=requested.BitDepthChroma)throw std::runtime_error("QSV changed requested pixel format");
            check(MFXVideoENCODE_Init(session,&params),"QSV encoder init");
            check(MFXVideoENCODE_GetVideoParam(session,&params),"QSV effective parameters");
            if(params.mfx.FrameInfo.FourCC!=requested.FourCC || params.mfx.FrameInfo.ChromaFormat!=requested.ChromaFormat || params.mfx.FrameInfo.BitDepthLuma!=requested.BitDepthLuma || params.mfx.FrameInfo.BitDepthChroma!=requested.BitDepthChroma)throw std::runtime_error("QSV changed initialized pixel format");
            if(params.mfx.GopRefDist!=1 || params.AsyncDepth!=1 || params.mfx.RateControlMethod!=mode || option2.LookAheadDepth!=0)
                throw std::runtime_error("QSV rejected low-latency parameters");
            if(use_vbr && !matches_vbr_rate(params,requested_target,p.peak_kbps))
                throw std::runtime_error("QSV did not apply the requested VBR budget");
        }catch(...){close();throw;}
    }
    void close(){if(session){MFXVideoENCODE_Close(session);MFXClose(session);session=nullptr;}if(loader){MFXUnload(loader);loader=nullptr;}}
    ~Qsv(){close();}
    bool variable_bitrate() const override { return params.mfx.RateControlMethod==MFX_RATECONTROL_VBR; }
    static uint32_t effective_kbps(const mfxVideoParam &value,mfxU16 field) {
        return uint32_t(field)*std::max(1u,unsigned(value.mfx.BRCParamMultiplier));
    }
    static bool matches_vbr_rate(const mfxVideoParam &value,uint32_t target,uint32_t limit) {
        const auto peak=effective_kbps(value,value.mfx.MaxKbps);
        return effective_kbps(value,value.mfx.TargetKbps)==target && peak>target && peak<=limit;
    }
    static void set_rate(mfxVideoParam &value,uint32_t kbps,uint32_t peak_kbps,uint32_t fps,bool use_vbr){
        auto multiplier=std::max(1u,(peak_kbps+65534)/65535);
        value.mfx.BRCParamMultiplier=mfxU16(multiplier);
        value.mfx.TargetKbps=mfxU16((kbps+multiplier-1)/multiplier);
        value.mfx.MaxKbps=use_vbr?mfxU16(peak_kbps/multiplier):value.mfx.TargetKbps;
        // A larger HRD buffer permits frame-size variation with no extra
        // submitted surfaces or lookahead. Two frames failed in the desktop trial.
        auto frames=use_vbr?4u:1u;
        value.mfx.BufferSizeInKB=mfxU16(std::min(65535u,std::max(1u,kbps/(8*fps*multiplier))*frames));
        value.mfx.InitialDelayInKB=value.mfx.BufferSizeInKB;
    }
    bool bitrate(uint32_t kbps,uint32_t peak_kbps) override {
        const bool use_vbr=vbr_supported_profile && !vbr_rejected && peak_kbps>kbps;
        if(use_vbr!=variable_bitrate())return false;
        // Keep the allocated buffer and multiplier so a rate-only change can
        // preserve the reconstructed reference image when the driver allows it.
        auto next=params;
        auto multiplier=std::max(1u,unsigned(params.mfx.BRCParamMultiplier));
        if((kbps+multiplier-1)/multiplier>65535 || (use_vbr && peak_kbps/multiplier>65535))return false;
        next.mfx.TargetKbps=mfxU16((kbps+multiplier-1)/multiplier);
        next.mfx.MaxKbps=use_vbr?mfxU16(peak_kbps/multiplier):next.mfx.TargetKbps;
        if(use_vbr && next.mfx.MaxKbps<=next.mfx.TargetKbps)return false;
        if(next.mfx.TargetKbps==params.mfx.TargetKbps && next.mfx.MaxKbps==params.mfx.MaxKbps)return true;
        const auto requested=effective_kbps(next,next.mfx.TargetKbps);
        mfxExtEncoderResetOption reset={};
        reset.Header={MFX_EXTBUFF_ENCODER_RESET_OPTION,sizeof(reset)};
        reset.StartNewSequence=use_vbr?MFX_CODINGOPTION_OFF:MFX_CODINGOPTION_ON;
        mfxExtBuffer *reset_extensions[]={extensions[0],extensions[1],extensions[2],&reset.Header};
        next.ExtParam=reset_extensions;next.NumExtParam=4;
        auto status=MFXVideoENCODE_Reset(session,&next);
        if(use_vbr && (status==MFX_ERR_INVALID_VIDEO_PARAM || status==MFX_ERR_INCOMPATIBLE_VIDEO_PARAM || status==MFX_ERR_UNSUPPORTED)) {
            reset.StartNewSequence=MFX_CODINGOPTION_ON;
            status=MFXVideoENCODE_Reset(session,&next);
        }
        if(status<0){check(MFXVideoENCODE_Reset(session,&params),"QSV restore after rejected reset");return false;}
        auto actual=next;check(MFXVideoENCODE_GetVideoParam(session,&actual),"QSV reconfigure readback");
        // A positive status (notably WRN_INCOMPATIBLE_VIDEO_PARAM on rate
        // recovery) can still apply the exact target. Trust checked readback,
        // including the low-delay input format, rather than treating it as a
        // rejected update and rebuilding an already correctly reset encoder.
        const auto &before=params.mfx.FrameInfo,&after=actual.mfx.FrameInfo;
        const bool preserved=before.FourCC==after.FourCC && before.Width==after.Width && before.Height==after.Height
            && before.CropX==after.CropX && before.CropY==after.CropY && before.CropW==after.CropW && before.CropH==after.CropH
            && before.ChromaFormat==after.ChromaFormat && before.BitDepthLuma==after.BitDepthLuma && before.BitDepthChroma==after.BitDepthChroma
            && before.FrameRateExtN==after.FrameRateExtN && before.FrameRateExtD==after.FrameRateExtD
            && actual.mfx.CodecId==params.mfx.CodecId && actual.AsyncDepth==1 && actual.mfx.GopRefDist==1
            && actual.mfx.RateControlMethod==params.mfx.RateControlMethod;
        const bool rate_applied=use_vbr?matches_vbr_rate(actual,requested,peak_kbps)
                                       :effective_kbps(actual,actual.mfx.TargetKbps)==requested;
        if(!preserved || !rate_applied || option2.LookAheadDepth!=0){check(MFXVideoENCODE_Reset(session,&params),"QSV restore after readback mismatch");return false;}
        actual.ExtParam=extensions;actual.NumExtParam=3;
        params=actual;return true;
    }
    Packet encode(ID3D11Texture2D *texture,uint64_t pts,bool key) override {
        Surface input;input.texture=texture;
        ComPtr<ID3D11Device> device;texture->GetDevice(&device);device->GetImmediateContext(&input.context);
        mfxFrameSurface1 surface={};surface.Info=params.mfx.FrameInfo;surface.Data.MemId=&input;surface.Data.TimeStamp=pts*90;
        mfxBitstream stream={};stream.Data=output.data();stream.MaxLength=mfxU32(output.size());
        mfxEncodeCtrl ctrl={};if(key)ctrl.FrameType=MFX_FRAMETYPE_I|MFX_FRAMETYPE_IDR|MFX_FRAMETYPE_REF;
        mfxSyncPoint sync=nullptr;auto deadline=std::chrono::steady_clock::now()+std::chrono::milliseconds(250);
        try {
        mfxStatus status;
        do {status=MFXVideoENCODE_EncodeFrameAsync(session,&ctrl,&surface,&stream,&sync);if(status==MFX_WRN_DEVICE_BUSY)std::this_thread::sleep_for(std::chrono::milliseconds(1));}
        while(status==MFX_WRN_DEVICE_BUSY && std::chrono::steady_clock::now()<deadline);
        check(status,"QSV submit");if(!sync)throw std::runtime_error("QSV buffered a frame in zero-delay mode");
        status=MFXVideoCORE_SyncOperation(session,sync,1000);check(status,"QSV completion");if(status!=MFX_ERR_NONE)throw std::runtime_error("QSV completion timed out");
        if(variable_bitrate()) {
            if(!stream.FrameType || !stream.DataLength)throw std::runtime_error("QSV VBR produced no encoded frame");
            const auto peak=effective_kbps(params,params.mfx.MaxKbps);
            if(uint64_t(stream.DataLength)*8>uint64_t(peak)*100)
                throw std::runtime_error("QSV VBR frame exceeds the 100 ms peak payload budget");
        }
        Packet packet;packet.pts=stream.TimeStamp/90;packet.key=(stream.FrameType & (MFX_FRAMETYPE_IDR|MFX_FRAMETYPE_I))!=0;
        packet.bytes.assign(stream.Data+stream.DataOffset,stream.Data+stream.DataOffset+stream.DataLength);return packet;
        }catch(...){
            // The SDK may retain the submitted surface even after a timeout or
            // MORE_DATA. Quiesce the session before stack storage is released.
            close();throw;
        }
    }
};
}
std::unique_ptr<Backend> qsv(ID3D11Device *device,const Params &p,int codec) {
    if(vbr_eligible(p,codec)) {
        try { return std::make_unique<Qsv>(device,p,codec,true); }
        catch(const std::runtime_error &) {
            // The runtime may expose HEVC but reject this VBR combination.
        }
    }
    return std::make_unique<Qsv>(device,p,codec,false);
}
