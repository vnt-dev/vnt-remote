//! 编解码协商。
//!
//! 服务端上报运行时探测到的编码能力 [`EncoderCap`](crate::pb::EncoderCap)，
//! 客户端上报经原生解码和 GPU 导入探测的可解码列表。
//! 综合服务端硬件编码与客户端硬件解码能力，按固定的九档优先级选择。

use crate::{pb, Codec};

/// 编码器能力（Rust 侧形式，避免在协商逻辑里反复转 proto）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderCap {
    pub hevc_hdr: bool,
    pub hevc_hdr444: bool,
    pub hevc444: bool,
    pub codec: Codec,
    pub hardware: bool,
    pub name: String,
}

impl EncoderCap {
    pub fn to_proto(&self) -> pb::EncoderCap {
        pb::EncoderCap {
            hevc_hdr: self.hevc_hdr,
            hevc_hdr444: self.hevc_hdr444,
            hevc444: self.hevc444,
            codec: self.codec.to_proto().into(),
            hardware: self.hardware,
            name: self.name.clone(),
        }
    }

    pub fn from_proto(c: &pb::EncoderCap) -> Option<Self> {
        Some(EncoderCap {
            hevc_hdr: c.hevc_hdr,
            hevc_hdr444: c.hevc_hdr444,
            hevc444: c.hevc444,
            codec: Codec::from_proto(c.codec())?,
            hardware: c.hardware,
            name: c.name.clone(),
        })
    }
}

/// 全硬件 AV1 > HEVC > H264 > 单方硬件 HEVC > H264 >
/// 纯软件 H264 > HEVC > 单方硬件 AV1。AV1 软件编码不参与协商。
fn score(cap: &EncoderCap, hardware_decode: bool) -> u32 {
    match (cap.codec, cap.hardware, hardware_decode) {
        (Codec::Av1, true, true) => 9,
        (Codec::Hevc, true, true) => 8,
        (Codec::H264, true, true) => 7,
        (Codec::Hevc, true, false) | (Codec::Hevc, false, true) => 6,
        (Codec::H264, true, false) | (Codec::H264, false, true) => 5,
        (Codec::H264, false, false) => 4,
        (Codec::Hevc, false, false) => 3,
        (Codec::Av1, true, false) => 2,
        (Codec::Av1, false, _) => 0,
    }
}

/// 从服务端能力与客户端可解码列表中选出编码。
///
/// `client_codecs` 为空表示客户端全支持（调试/非 webview 客户端）。
pub fn negotiate(server_caps: &[EncoderCap], client_codecs: &[Codec]) -> Option<EncoderCap> {
    negotiate_with_decoder_hardware(server_caps, client_codecs, &[])
}

/// 硬件解码能力列表为空时按软件解码处理。
/// 手动指定编码由 `client_codecs` 限定为单个编码，仍优先该编码的硬件编码器。
pub fn negotiate_with_decoder_hardware(
    server_caps: &[EncoderCap],
    client_codecs: &[Codec],
    client_hardware_codecs: &[Codec],
) -> Option<EncoderCap> {
    server_caps
        .iter()
        .filter(|c| c.codec != Codec::Av1 || c.hardware)
        .filter(|c| client_codecs.is_empty() || client_codecs.contains(&c.codec))
        .max_by_key(|c| score(c, client_hardware_codecs.contains(&c.codec)))
        .cloned()
}

/// Chroma and dynamic range are independent requests; capabilities describe
/// complete formats. HDR may fall back to 4:2:0 without changing the preference.
#[allow(clippy::too_many_arguments)]
pub fn negotiate_format(
    server: &[EncoderCap],
    codecs: &[Codec],
    hardware: &[Codec],
    chroma: pb::ChromaSampling,
    hdr: bool,
    hevc_hdr: bool,
    hevc_hdr444: bool,
    hevc444: bool,
) -> Option<(EncoderCap, pb::VideoFormat)> {
    if hdr
        && chroma == pb::ChromaSampling::Chroma444
        && hevc_hdr444
        && hardware.contains(&Codec::Hevc)
        && (codecs.is_empty() || codecs.contains(&Codec::Hevc))
    {
        if let Some(cap) = server
            .iter()
            .find(|c| c.codec == Codec::Hevc && c.hardware && c.hevc_hdr444)
        {
            return Some((cap.clone(), pb::VideoFormat::VideoHdr44410));
        }
    }
    if hdr
        && hevc_hdr
        && hardware.contains(&Codec::Hevc)
        && (codecs.is_empty() || codecs.contains(&Codec::Hevc))
    {
        if let Some(cap) = server
            .iter()
            .find(|c| c.codec == Codec::Hevc && c.hardware && c.hevc_hdr)
        {
            return Some((cap.clone(), pb::VideoFormat::VideoHdr42010));
        }
    }
    if chroma == pb::ChromaSampling::Chroma444
        && hevc444
        && hardware.contains(&Codec::Hevc)
        && (codecs.is_empty() || codecs.contains(&Codec::Hevc))
    {
        if let Some(cap) = server
            .iter()
            .find(|c| c.codec == Codec::Hevc && c.hardware && c.hevc444)
        {
            return Some((cap.clone(), pb::VideoFormat::VideoYuv4448));
        }
    }
    negotiate_with_decoder_hardware(server, codecs, hardware)
        .map(|cap| (cap, pb::VideoFormat::VideoYuv4208))
}

pub fn format_reason(chroma: pb::ChromaSampling, hdr: bool, actual: pb::VideoFormat) -> String {
    let mut reasons = Vec::new();
    if hdr
        && !matches!(
            actual,
            pb::VideoFormat::VideoHdr42010 | pb::VideoFormat::VideoHdr44410
        )
    {
        reasons.push("HDR 链路不可用，使用 SDR");
    }
    if chroma == pb::ChromaSampling::Chroma444
        && !matches!(
            actual,
            pb::VideoFormat::VideoYuv4448 | pb::VideoFormat::VideoHdr44410
        )
    {
        reasons.push("所选组合不支持 4:4:4，使用 4:2:0");
    }
    reasons.join("；")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(codec: Codec, hw: bool) -> EncoderCap {
        EncoderCap {
            hevc_hdr: false,
            hevc_hdr444: false,
            hevc444: false,
            codec,
            hardware: hw,
            name: format!("{codec:?}-{hw}"),
        }
    }

    fn all() -> [Codec; 3] {
        [Codec::Av1, Codec::Hevc, Codec::H264]
    }

    #[test]
    fn chroma_requires_both_hardware_probes_and_respects_explicit_codec() {
        let mut hevc = cap(Codec::Hevc, true);
        hevc.hevc444 = true;
        let caps = [cap(Codec::Av1, true), hevc.clone()];
        assert_eq!(
            negotiate_format(
                &caps,
                &all(),
                &all(),
                pb::ChromaSampling::Chroma444,
                false,
                false,
                false,
                true
            ),
            Some((hevc.clone(), pb::VideoFormat::VideoYuv4448))
        );
        for (full, verified, hardware, codecs) in [
            (false, true, all().to_vec(), all().to_vec()),
            (true, false, all().to_vec(), all().to_vec()),
            (true, true, vec![], all().to_vec()),
            (true, true, all().to_vec(), vec![Codec::Av1]),
        ] {
            assert_eq!(
                negotiate_format(
                    &caps,
                    &codecs,
                    &hardware,
                    if full {
                        pb::ChromaSampling::Chroma444
                    } else {
                        pb::ChromaSampling::Chroma420
                    },
                    false,
                    false,
                    false,
                    verified
                )
                .unwrap()
                .1,
                pb::VideoFormat::VideoYuv4208
            );
        }
        hevc.hardware = false;
        assert_eq!(
            negotiate_format(
                &[hevc],
                &all(),
                &all(),
                pb::ChromaSampling::Chroma444,
                false,
                false,
                false,
                true
            )
            .unwrap()
            .1,
            pb::VideoFormat::VideoYuv4208
        );
    }

    #[test]
    fn independent_chroma_hdr_matrix_and_verified_fallbacks() {
        for chroma in [pb::ChromaSampling::Chroma420, pb::ChromaSampling::Chroma444] {
            for hdr in [false, true] {
                for server_hdr in [false, true] {
                    for client_hdr in [false, true] {
                        let mut hevc = cap(Codec::Hevc, true);
                        hevc.hevc444 = true;
                        hevc.hevc_hdr = server_hdr;
                        let (_, actual) = negotiate_format(
                            &[hevc],
                            &all(),
                            &all(),
                            chroma,
                            hdr,
                            client_hdr,
                            false,
                            true,
                        )
                        .unwrap();
                        let want_hdr = hdr && server_hdr && client_hdr;
                        let expected = if want_hdr {
                            pb::VideoFormat::VideoHdr42010
                        } else if chroma == pb::ChromaSampling::Chroma444 {
                            pb::VideoFormat::VideoYuv4448
                        } else {
                            pb::VideoFormat::VideoYuv4208
                        };
                        assert_eq!(actual, expected);
                        let reason = format_reason(chroma, hdr, actual);
                        assert_eq!(reason.contains("HDR 链路不可用"), hdr && !want_hdr);
                        assert_eq!(
                            reason.contains("4:4:4"),
                            chroma == pb::ChromaSampling::Chroma444 && want_hdr
                        );
                    }
                }
            }
        }
        let mut hevc = cap(Codec::Hevc, true);
        hevc.hevc_hdr = true;
        for (codecs, hardware) in [
            (vec![Codec::H264], all().to_vec()),
            (all().to_vec(), vec![]),
        ] {
            let (_, actual) = negotiate_format(
                &[hevc.clone(), cap(Codec::H264, true)],
                &codecs,
                &hardware,
                pb::ChromaSampling::Chroma420,
                true,
                true,
                false,
                true,
            )
            .unwrap();
            assert_eq!(actual, pb::VideoFormat::VideoYuv4208);
        }
    }

    #[test]
    fn hdr444_requires_its_own_capabilities_and_respects_preferences() {
        for server444 in [false, true] {
            for client444 in [false, true] {
                for want_hdr in [false, true] {
                    for chroma in [pb::ChromaSampling::Chroma420, pb::ChromaSampling::Chroma444] {
                        for allowed in [false, true] {
                            let mut hevc = cap(Codec::Hevc, true);
                            hevc.hevc_hdr = true;
                            hevc.hevc444 = true;
                            hevc.hevc_hdr444 = server444;
                            let hardware = if allowed { all().to_vec() } else { vec![] };
                            let (_, format) = negotiate_format(
                                &[hevc],
                                &[Codec::Hevc],
                                &hardware,
                                chroma,
                                want_hdr,
                                true,
                                client444,
                                true,
                            )
                            .unwrap();
                            let expected = if !allowed {
                                pb::VideoFormat::VideoYuv4208
                            } else if want_hdr
                                && chroma == pb::ChromaSampling::Chroma444
                                && server444
                                && client444
                            {
                                pb::VideoFormat::VideoHdr44410
                            } else if want_hdr {
                                pb::VideoFormat::VideoHdr42010
                            } else if chroma == pb::ChromaSampling::Chroma444 {
                                pb::VideoFormat::VideoYuv4448
                            } else {
                                pb::VideoFormat::VideoYuv4208
                            };
                            assert_eq!(format, expected);
                            if format == pb::VideoFormat::VideoHdr44410 {
                                assert!(format_reason(chroma, want_hdr, format).is_empty());
                            }
                            let wire = cap(Codec::Hevc, true).to_proto();
                            assert!(!EncoderCap::from_proto(&wire).unwrap().hevc_hdr444);
                        }
                    }
                }
            }
        }
        let mut hevc = cap(Codec::Hevc, true);
        hevc.hevc_hdr444 = true;
        assert_eq!(EncoderCap::from_proto(&hevc.to_proto()), Some(hevc.clone()));
        let (_, format) = negotiate_format(
            &[hevc, cap(Codec::H264, true)],
            &[Codec::H264],
            &all(),
            pb::ChromaSampling::Chroma444,
            true,
            true,
            true,
            true,
        )
        .unwrap();
        assert_eq!(format, pb::VideoFormat::VideoYuv4208);
    }

    #[test]
    fn hardware_beats_newer_software() {
        let caps = [cap(Codec::H264, true), cap(Codec::Av1, false)];
        let got = negotiate_with_decoder_hardware(&caps, &all(), &all()).unwrap();
        assert_eq!(got.codec, Codec::H264);
        assert!(got.hardware);
    }

    #[test]
    fn among_hardware_picks_newest() {
        let caps = [
            cap(Codec::H264, true),
            cap(Codec::Hevc, true),
            cap(Codec::Av1, true),
        ];
        let got = negotiate_with_decoder_hardware(&caps, &all(), &all()).unwrap();
        assert_eq!(got.codec, Codec::Av1);
    }

    #[test]
    fn client_side_filter() {
        let caps = [cap(Codec::H264, true), cap(Codec::Hevc, true)];
        let got = negotiate(&caps, &[Codec::H264]).unwrap();
        assert_eq!(got.codec, Codec::H264);
        // 客户端只能解 HEVC 时选 HEVC
        let got = negotiate(&caps, &[Codec::Hevc]).unwrap();
        assert_eq!(got.codec, Codec::Hevc);
    }

    #[test]
    fn software_fallback() {
        let caps = [cap(Codec::H264, false)];
        let got = negotiate(&caps, &all()).unwrap();
        assert_eq!(got.codec, Codec::H264);
        assert!(!got.hardware);
    }

    #[test]
    fn software_av1_encoder_is_never_negotiated() {
        let caps = [cap(Codec::Av1, false)];
        assert!(negotiate(&caps, &all()).is_none());

        let caps = [cap(Codec::Av1, false), cap(Codec::H264, false)];
        assert_eq!(negotiate(&caps, &all()), Some(cap(Codec::H264, false)));
    }

    #[test]
    fn no_intersection_none() {
        let caps = [cap(Codec::Hevc, true)];
        assert!(negotiate(&caps, &[Codec::H264]).is_none());
        assert!(negotiate(&[], &all()).is_none());
    }

    #[test]
    fn automatic_priority_for_every_pair_and_hardware_direction() {
        // Descending priority; either endpoint may supply the single hardware side.
        let ranked = [
            (Codec::Av1, true, true),
            (Codec::Hevc, true, true),
            (Codec::H264, true, true),
            (Codec::Hevc, true, false),
            (Codec::Hevc, false, true),
            (Codec::H264, true, false),
            (Codec::H264, false, true),
            (Codec::H264, false, false),
            (Codec::Hevc, false, false),
            (Codec::Av1, true, false),
        ];
        for (index, &(codec, encode_hw, decode_hw)) in ranked.iter().enumerate() {
            for &(other_codec, other_encode_hw, other_decode_hw) in &ranked[index + 1..] {
                if codec == other_codec && decode_hw != other_decode_hw {
                    continue; // A decoder has one hardware capability per codec.
                }
                let preferred = cap(codec, encode_hw);
                let other = cap(other_codec, other_encode_hw);
                let hardware: Vec<_> = [(codec, decode_hw), (other_codec, other_decode_hw)]
                    .into_iter()
                    .filter_map(|(c, hw)| hw.then_some(c))
                    .collect();
                for caps in [
                    [preferred.clone(), other.clone()],
                    [other.clone(), preferred.clone()],
                ] {
                    assert_eq!(
                        negotiate_with_decoder_hardware(&caps, &all(), &hardware),
                        Some(preferred.clone()),
                        "candidates={caps:?}, hardware_decode={hardware:?}",
                    );
                }
            }
        }
    }

    #[test]
    fn software_clients_prefer_h264_over_hevc_and_av1() {
        let caps = [
            cap(Codec::Av1, true),
            cap(Codec::Hevc, false),
            cap(Codec::H264, false),
        ];
        assert_eq!(negotiate(&caps, &all()).unwrap(), cap(Codec::H264, false));
        assert_eq!(
            negotiate(&caps[..2], &all()).unwrap(),
            cap(Codec::Hevc, false)
        );
    }

    #[test]
    fn explicit_codec_stays_selected_and_prefers_hardware_encoding() {
        let caps = [cap(Codec::H264, true), cap(Codec::Av1, true)];
        for hardware in [vec![], all().to_vec()] {
            assert_eq!(
                negotiate_with_decoder_hardware(&caps, &[Codec::Av1], &hardware),
                Some(cap(Codec::Av1, true)),
            );
        }
    }
}
