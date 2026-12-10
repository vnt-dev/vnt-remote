#pragma once
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <dxgi1_6.h>
#include <wrl/client.h>
#include <algorithm>
#include <array>
#include <chrono>
#include <cstring>
#include <memory>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>
using Microsoft::WRL::ComPtr;
struct Params { uint32_t full_chroma,hdr,width,height,fps,kbps,peak_kbps,gop,quality; };
struct EncodeStages { uint64_t transfer_us=0,transform_us=0,codec_us=0; };
struct Packet { std::vector<uint8_t> bytes; uint64_t pts=0; bool key=false; };
inline void hr(HRESULT result) { if(FAILED(result)) throw std::runtime_error("D3D11 HRESULT="+std::to_string(uint32_t(result))); }
struct Backend {
    virtual ~Backend()=default;
    virtual Packet encode(ID3D11Texture2D *,uint64_t,bool)=0;
    // 0: applied; 1: replacement required; negative failures are exceptions.
    virtual bool bitrate(uint32_t kbps, uint32_t peak_kbps)=0;
    virtual bool variable_bitrate() const {return false;}
};
std::unique_ptr<Backend> qsv(ID3D11Device *,const Params &,int);
std::unique_ptr<Backend> nvenc(ID3D11Device *,const Params &,int);
std::unique_ptr<Backend> amf_encoder(ID3D11Device *,const Params &,int);
