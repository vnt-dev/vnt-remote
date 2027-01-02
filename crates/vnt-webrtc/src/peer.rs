use super::{
    media::{HevcLimits, MediaTime, Packetizer, Stream},
    Open,
};
use anyhow::{ensure, Context, Result};
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use vnt_proto::{control::ControlMessage as Msg, pb, screen};
use webrtc::{
    api::{
        interceptor_registry::{configure_rtcp_reports, configure_twcc_receiver_only},
        media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS},
        setting_engine::SettingEngine,
        APIBuilder,
    },
    data_channel::RTCDataChannel,
    ice_transport::ice_server::RTCIceServer,
    interceptor::registry::Registry,
    peer_connection::{
        configuration::RTCConfiguration, sdp::session_description::RTCSessionDescription,
        RTCPeerConnection,
    },
    rtp_transceiver::{
        rtp_codec::{
            RTCRtpCodecCapability, RTCRtpCodecParameters, RTCRtpHeaderExtensionCapability,
            RTPCodecType,
        },
        RTCPFeedback,
    },
    track::track_local::track_local_static_rtp::TrackLocalStaticRTP,
};

type Tx = mpsc::Sender<Value>;
type Rx = mpsc::Receiver<Value>;
fn number(v: &Value) -> u32 {
    v.as_u64()
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default()
}
fn hello(m: &Value, read_only: bool, hevc: bool) -> pb::Hello {
    let fps = number(&m["fps"]).clamp(1, 144);
    let bitrate_kbps = number(&m["mbps"]).clamp(1, 500) * 1000;
    let size = (
        number(&m["width"]).clamp(240, 8192) & !1,
        number(&m["height"]).clamp(240, 8192) & !1,
    );
    let codec = if hevc {
        pb::Codec::Hevc
    } else {
        pb::Codec::H264
    } as i32;
    pb::Hello {
        proto_ver: vnt_proto::PROTO_VER,
        system: pb::OperatingSystem::Other as i32,
        transport: 2,
        view_only: read_only,
        color_depth: 24,
        desktop_effects: Some(pb::DesktopEffects {
            show_wallpaper: true,
            drag_full_windows: false,
        }),
        chroma_sampling: 1,
        codecs: vec![codec],
        fps,
        bitrate_kbps,
        audio_enabled: m["audio"] == true,
        resolution_mode: 1,
        target_width: size.0,
        target_height: size.1,
        virtual_display: Some(pb::VirtualDisplay {
            mode: "auto".into(),
            width: size.0,
            height: size.1,
            hz: match fps {
                90 | 120 | 144 => fps,
                _ => 60,
            },
            hi_dpi: false,
        }),
        capabilities: vnt_proto::CAP_TEXT
            | vnt_proto::CAP_VIRTUAL
            | vnt_proto::CAP_EXCLUSIVE
            | if m["cursor"] == true {
                vnt_proto::CAP_CURSOR
            } else {
                0
            },
        ..Default::default()
    }
}
// Shape data follows the header on the ordered channel. Keep each SCTP message
// small even for 256px accessibility cursors with a separate XOR plane.
async fn send_cursor(control: &RTCDataChannel, update: pb::CursorUpdate) -> Result<()> {
    ensure!(vnt_proto::cursor::valid(&update), "无效的光标更新");
    let shape = update.shape.as_ref().map(|s| {
        json!({
            "width":s.width, "height":s.height, "hotX":s.hotspot_x, "hotY":s.hotspot_y,
            "invert":!s.invert.is_empty()
        })
    });
    let header = json!({
        "op":"cursor", "x":update.x, "y":update.y, "width":update.source_width,
        "height":update.source_height, "visible":update.visible,
        "id":update.shape_id.to_string(), "shape":shape
    });
    control.send_text(header.to_string()).await?;
    if let Some(shape) = update.shape {
        for plane in [shape.rgba, shape.invert] {
            let mut data = bytes::Bytes::from(plane);
            while !data.is_empty() {
                let chunk = data.split_to(data.len().min(16 * 1024));
                control.send(&chunk).await?;
            }
        }
    }
    Ok(())
}

fn codec(sdp: &str, hevc: bool) -> Result<(RTCRtpCodecParameters, Option<HevcLimits>)> {
    let mime = if hevc { MIME_TYPE_HEVC } else { MIME_TYPE_H264 };
    let mut selected = None;
    for line in sdp.lines() {
        let Some(mapping) = line.strip_prefix("a=rtpmap:") else {
            continue;
        };
        let Some((pt, name)) = mapping.split_once(' ') else {
            continue;
        };
        if !name.eq_ignore_ascii_case(&format!("{}/90000", &mime[6..])) {
            continue;
        }
        let fmtp = sdp
            .lines()
            .find_map(|s| s.strip_prefix(&format!("a=fmtp:{pt} ")))
            .unwrap_or_default();
        let params: std::collections::HashMap<_, _> = fmtp
            .split(';')
            .filter_map(|s| s.trim().split_once('='))
            .collect();
        let limits = if hevc {
            let Some(limits) = HevcLimits::offered(&params) else {
                continue;
            };
            Some(limits)
        } else if params.get("packetization-mode") == Some(&"1") {
            None
        } else {
            continue;
        };
        if selected
            .as_ref()
            .is_some_and(|(_, previous)| *previous >= limits)
        {
            continue;
        }
        let feedback = [
            ("nack", ""),
            ("nack", "pli"),
            ("ccm", "fir"),
            ("goog-remb", ""),
        ]
        .into_iter()
        .map(|(typ, parameter)| RTCPFeedback {
            typ: typ.into(),
            parameter: parameter.into(),
        })
        .collect();
        let format = RTCRtpCodecParameters {
            payload_type: pt.parse()?,
            capability: RTCRtpCodecCapability {
                mime_type: mime.into(),
                clock_rate: 90000,
                sdp_fmtp_line: fmtp.to_owned(),
                rtcp_feedback: feedback,
                ..Default::default()
            },
            ..Default::default()
        };
        selected = Some((format, limits));
    }
    selected.with_context(|| format!("浏览器未提供兼容的 {mime} 接收格式"))
}
fn rtx_codec(sdp: &str, video: &RTCRtpCodecParameters) -> Option<RTCRtpCodecParameters> {
    let primary = video.payload_type;
    let mapping = format!(
        "a=rtpmap:{primary} {}/90000",
        &video.capability.mime_type[6..]
    );
    let media = sdp
        .split("\nm=")
        .map(|s| s.strip_prefix("m=").unwrap_or(s))
        .find(|s| {
            s.starts_with("video ")
                && s.lines().any(|line| line.eq_ignore_ascii_case(&mapping))
                && s.lines()
                    .find_map(|line| line.strip_prefix(&format!("a=fmtp:{primary} ")))
                    .unwrap_or_default()
                    == video.capability.sdp_fmtp_line
        })?;
    let offered: Vec<_> = media
        .lines()
        .next()?
        .split_ascii_whitespace()
        .skip(3)
        .collect();
    if !offered.contains(&primary.to_string().as_str()) {
        return None;
    }
    for line in media.lines() {
        let Some((pt, name)) = line
            .strip_prefix("a=rtpmap:")
            .and_then(|s| s.split_once(' '))
        else {
            continue;
        };
        if !name.eq_ignore_ascii_case("rtx/90000") || !offered.contains(&pt) {
            continue;
        }
        let Some(payload_type) = pt
            .parse::<u8>()
            .ok()
            .filter(|pt| *pt <= 127 && *pt != primary)
        else {
            continue;
        };
        let Some(fmtp) = media
            .lines()
            .find_map(|s| s.strip_prefix(&format!("a=fmtp:{pt} ")))
        else {
            continue;
        };
        let mut apt = fmtp
            .split(';')
            .filter_map(|s| s.trim().split_once('='))
            .filter(|(key, _)| key.trim() == "apt");
        if apt
            .next()
            .and_then(|(_, value)| value.trim().parse::<u8>().ok())
            != Some(primary)
            || apt.next().is_some()
        {
            continue;
        }
        return Some(RTCRtpCodecParameters {
            payload_type,
            capability: RTCRtpCodecCapability {
                mime_type: "video/rtx".into(),
                clock_rate: 90000,
                sdp_fmtp_line: format!("apt={primary}"),
                ..Default::default()
            },
            ..Default::default()
        });
    }
    None
}
fn media_api(
    sdp: &str,
    video: &RTCRtpCodecParameters,
    audio: &RTCRtpCodecParameters,
) -> Result<webrtc::api::API> {
    let mut engine = MediaEngine::default();
    engine.register_codec(video.clone(), RTPCodecType::Video)?;
    if let Some(rtx) = rtx_codec(sdp, video) {
        engine.register_codec(rtx, RTPCodecType::Video)?;
    }
    engine.register_header_extension(
        RTCRtpHeaderExtensionCapability {
            uri: super::media::PLAYOUT.uri().into_owned(),
        },
        RTPCodecType::Video,
        None,
    )?;
    for kind in [RTPCodecType::Video, RTPCodecType::Audio] {
        engine.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: webrtc::sdp::extmap::ABS_SEND_TIME_URI.into(),
            },
            kind,
            None,
        )?;
    }
    engine.register_codec(audio.clone(), RTPCodecType::Audio)?;
    let mut registry = Registry::new();
    registry.add(Box::new(super::nack::ResponderBuilder));
    registry.add(Box::new(
        webrtc::interceptor::nack::generator::Generator::builder(),
    ));
    let registry = configure_rtcp_reports(registry);
    let registry = configure_twcc_receiver_only(registry, &mut engine)?;
    let mut settings = SettingEngine::default();
    settings.enable_sender_rtx(true);
    Ok(APIBuilder::new()
        .with_setting_engine(settings)
        .with_media_engine(engine)
        .with_interceptor_registry(registry)
        .build())
}
pub async fn run(
    sid: &str,
    view_only: bool,
    open: Open,
    ice: Value,
    mut input: Rx,
    output: &Tx,
) -> Result<()> {
    let mut offer = tokio::time::timeout(Duration::from_secs(30), input.recv())
        .await?
        .context("连接已关闭")?;
    while offer["op"] == "offer" {
        let hevc = offer["codec"] == "h265";
        let result = answer(sid, &open, view_only, &offer, &ice, &mut input, output).await;
        match result {
            Ok(Some(next)) => offer = next,
            Ok(None) => return Ok(()),
            Err(e) if hevc && offer["auto"] == true => {
                output
                    .send(json!({"sid":sid,"op":"fallback","reason":e.to_string()}))
                    .await?;
                offer = tokio::time::timeout(Duration::from_secs(12), async {
                    loop {
                        let msg = input.recv().await?;
                        if msg["op"] == "offer" {
                            return Some(msg);
                        }
                    }
                })
                .await?
                .context("连接已关闭")?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
async fn answer(
    sid: &str,
    open: &Open,
    readonly: bool,
    m: &Value,
    ice: &Value,
    input: &mut Rx,
    output: &Tx,
) -> Result<Option<Value>> {
    let hevc = m["codec"] == "h265";
    let offer: RTCSessionDescription = serde_json::from_value(m["sdp"].clone())?;
    let (video, limits) = codec(&offer.sdp, hevc)?;
    let audio = RTCRtpCodecParameters {
        payload_type: 111,
        capability: RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.into(),
            clock_rate: 48000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=1;stereo=1".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let api = media_api(&offer.sdp, &video, &audio)?;
    let ice_servers = ice
        .as_array()
        .context("ICE 列表无效")?
        .iter()
        .map(|s| RTCIceServer {
            urls: serde_json::from_value(s["urls"].clone()).unwrap_or_default(),
            username: s["username"].as_str().unwrap_or_default().into(),
            credential: s["credential"].as_str().unwrap_or_default().into(),
        })
        .collect();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers,
            ..Default::default()
        })
        .await?,
    );
    let _guard = ClosePeer(pc.clone());
    let mut tasks = tokio::task::JoinSet::new();
    let (feedback, mut feedback_rx) = mpsc::channel(8);
    let mut tracks = vec![];
    for (params, name) in [(video, "video"), (audio, "audio")] {
        if name == "audio" && m["audio"] != true {
            continue;
        }
        let track = Arc::new(TrackLocalStaticRTP::new(
            params.capability,
            name.into(),
            "desktop".into(),
        ));
        let sender = pc.add_track(track.clone()).await?;
        let tx = feedback.clone();
        tasks.spawn(async move {
            use webrtc::rtcp::payload_feedbacks::{
                full_intra_request::FullIntraRequest,
                picture_loss_indication::PictureLossIndication,
                receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate,
            };
            while let Ok((packets, _)) = sender.read_rtcp().await {
                for p in packets {
                    if p.as_any().is::<PictureLossIndication>()
                        || p.as_any().is::<FullIntraRequest>()
                    {
                        let _ = tx.try_send(0);
                    }
                    if let Some(remb) = p.as_any().downcast_ref::<ReceiverEstimatedMaximumBitrate>()
                    {
                        let _ = tx.try_send((remb.bitrate / 1000.) as u32);
                    }
                }
            }
        });
        tracks.push(Stream::new(track));
    }
    let (control_tx, mut control_rx) = mpsc::channel(1);
    let (commands, mut incoming) = mpsc::channel(128);
    pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let commands = commands.clone();
        let opened = control_tx.clone();
        Box::pin(async move {
            let motion = dc.label() == "move";
            if dc.label() == "control" {
                let channel = Arc::downgrade(&dc);
                dc.on_open(Box::new(move || {
                    Box::pin(async move {
                        if let Some(channel) = channel.upgrade() {
                            let _ = opened.try_send(channel);
                        }
                    })
                }));
            } else if !motion {
                return;
            }
            dc.on_message(Box::new(move |msg| {
                let tx = commands.clone();
                Box::pin(async move {
                    if msg.data.len() > 65536 {
                        return;
                    }
                    if let Ok(m) = serde_json::from_slice::<Value>(&msg.data) {
                        if motion {
                            if m["op"] == "move" {
                                let _ = tx.try_send(m);
                            }
                        } else {
                            let _ = tx.send(m).await;
                        }
                    }
                })
            }));
        })
    }));
    negotiate(&pc, sid, offer, output).await?;
    // ICE can fail before SCTP opens. Keep servicing signaling while the
    // browser gathers replacement candidates, under one startup deadline.
    let deadline = tokio::time::sleep(Duration::from_secs(25));
    tokio::pin!(deadline);
    let control = loop {
        tokio::select! {
            _ = &mut deadline => anyhow::bail!("控制通道连接超时，请检查 ICE 和 TURN 配置"),
            channel = control_rx.recv() => break channel.context("控制通道未打开")?,
            signal = input.recv() => {
                let Some(signal) = signal else { return Ok(None) };
                match signal["op"].as_str() {
                    Some("offer") if signal["restart"] == true => {
                        let offer = serde_json::from_value(signal["sdp"].clone())?;
                        negotiate(&pc, sid, offer, output).await?;
                    }
                    Some("offer") => return Ok(Some(signal)),
                    Some("bye") => return Ok(None),
                    _ => {}
                }
            }
        }
    };
    let request = hello(m, readonly, hevc);
    let independent_cursor = request.capabilities & vnt_proto::CAP_CURSOR != 0;
    let mut embedded_cursor = None;
    let limit = request.bitrate_kbps;
    let (mut channel, host) = vnt_net::session::local_pair();
    let mut serving = open(request, host);
    let mut state = pb::ScreensState::default();
    let mut view_only = true;
    let mut clipboard = false;
    let mut order = vnt_proto::input::Sender::default();
    let mut last_move = 0;
    let mut keepalive = tokio::time::interval(Duration::from_secs(3));
    let mut packetizer = Packetizer::new(limits);
    let mut waiting = true;
    let mut presented = false;
    let mut frame_timestamp = None;
    let mut feedback_sequence = 0;
    // Once SCTP opens, ICE has already measured the path. A full-rate burst on
    // a long round trip can fill the relay queue before the first loss report.
    let slow_start = pc.get_stats().await.reports.values().any(|report| {
        matches!(report, webrtc::stats::StatsReportType::CandidatePair(pair)
            if pair.nominated && pair.state == webrtc::ice::candidate::CandidatePairState::Succeeded
                && pair.current_round_trip_time >= 0.2)
    });
    let mut budget = BrowserBudget::new(limit, slow_start);
    loop {
        tokio::select! {
            result=&mut serving=>{
                result?;
                // A rejected host sends Denied and returns Ok in the same poll.
                // The queued reason must reach the codec fallback path before closing ICE.
                if state.revision == 0 {
                    return Err(startup_error(&mut channel));
                }
                return Ok(None);
            },
            signal=input.recv()=>{
                let Some(signal)=signal else{return Ok(None)};
                match signal["op"].as_str(){
                    Some("offer") if signal["restart"]==true=>{
                        negotiate(&pc,sid,serde_json::from_value(signal["sdp"].clone())?,output).await?;
                        waiting=true;
                        presented=false;
                        frame_timestamp=None;
                        channel.send_owned(Msg::RequestKeyframe).await?;
                    },
                    Some("offer")=>{channel.send_owned(Msg::SessionEnd(Default::default())).await?;return Ok(Some(signal))},
                    Some("bye")=>{channel.send_owned(Msg::SessionEnd(Default::default())).await?;let _=tokio::time::timeout(Duration::from_secs(2),&mut serving).await;return Ok(None)},
                    _=>{}
                }
            }
            _=keepalive.tick()=>{channel.send_owned(Msg::Ping(Default::default())).await?;}
            Some(estimate)=feedback_rx.recv()=>{
                if estimate == 0 {
                    channel.send_owned(Msg::RequestKeyframe).await?;
                } else {
                    budget.receiver_estimate(estimate, Instant::now());
                    channel.send_owned(budget.message()).await?;
                }
            }
            Some(cmd)=incoming.recv()=>{
                if cmd["op"]=="presented" && cmd["revision"].as_u64()==Some(state.revision)
                    && frame_timestamp.is_some_and(|ts|cmd["timestamp"].as_u64()==Some(ts as u64)){
                    presented=true;
                    continue
                }
                if cmd["op"]=="keyframe" {
                    channel.send_owned(Msg::RequestKeyframe).await?;
                    continue
                }
                if cmd["op"]=="network" {
                    budget.packet_loss(number(&cmd["loss"]), Instant::now());
                    channel.send_owned(budget.message()).await?;
                    if presented {
                        if let Some(report) = browser_feedback(&cmd, &state, feedback_sequence + 1) {
                            feedback_sequence += 1;
                            channel.send_owned(report).await?;
                        }
                    }
                    continue
                }
                if !presented && !matches!(cmd["op"].as_str(),Some("reset"|"select"|"display")){continue}
                for mut message in browser_input(&cmd,&state,view_only,clipboard,&mut last_move){order.stamp(&mut message);channel.send_owned(message).await?;}
            }
            msg=channel.recv()=>match msg?.context("被控会话已关闭")? {
                Msg::Denied(reason)=>anyhow::bail!("{}",reason.reason),
                Msg::Welcome(w)=>{
                    ensure!(w.codec()==if hevc {pb::Codec::Hevc}else{pb::Codec::H264},"编码协商不匹配");
                    view_only=readonly||w.view_only;
                    clipboard=!view_only && w.capabilities & vnt_proto::CAP_TEXT!=0;
                    control.send_text(json!({"op":"welcome","viewOnly":view_only,"clipboard":clipboard,"capabilities":w.capabilities,"codec":w.codec,"system":vnt_proto::system::name(vnt_proto::system::local())}).to_string()).await?;
                }
                Msg::ScreensState(next)=>{
                    let route=|s:&pb::ScreensState|s.screens.iter().find(|v|v.stream_id==s.active_stream_id).map(|v|(v.stream_id,v.generation,v.available,v.epoch));
                    let changed=route(&state)!=route(&next);
                    if changed {
                        embedded_cursor=None;
                        if state.active_stream_id!=next.active_stream_id {packetizer.reset(vec![]);}
                        waiting=true;
                        presented=false;
                        frame_timestamp=None;
                        if budget.kbps < limit {
                            channel.send_owned(budget.message()).await?;
                        }
                        channel.send_owned(Msg::RequestKeyframe).await?;
                    }
                    state=next;
                    let screens:Vec<_>=state.screens.iter().map(|s|json!({"id":s.stream_id,"name":s.name,"width":s.width,"height":s.height,"available":s.available,"reason":s.reason,"virtualDisplay":s.virtual_display})).collect();
                    control.send_text(json!({"op":"screens","screens":screens,"active":state.active_stream_id,"revision":state.revision,"changed":changed,"timestamp":frame_timestamp,"error":state.display_error}).to_string()).await?;
                }
                Msg::ScreenPacket(p) if p.stream_id==state.active_stream_id=>{
                    let active = state.screens.iter().any(|s|s.stream_id==p.stream_id && s.generation==p.generation && s.available);
                    match screen::unwrap(&p){
                        Some(Msg::StreamReset(reset))=>{waiting=true;presented=false;frame_timestamp=None;embedded_cursor=None;packetizer.reset(reset.decoder_config);}
                        Some(Msg::CursorUpdate(update)) if active && independent_cursor=>{
                            send_cursor(&control,update).await?;
                        }
                        Some(Msg::VideoFrame(f)) if active && (!waiting||f.keyframe)=>{
                            let packets=packetizer.frame(f.data,f.keyframe)?;
                            if packets.is_empty(){continue}
                            let embedded=f.dependencies.as_ref().is_none_or(|d|d.cursor_embedded);
                            if independent_cursor && embedded_cursor!=Some(embedded) {
                                control.send_text(json!({"op":"cursorMode","embedded":embedded}).to_string()).await?;
                                embedded_cursor=Some(embedded);
                            }
                            let capture_us = f.dependencies.and_then(|d| d.timing).map(|t| t.capture_start_us);
                            tracks[0].write(MediaTime::Video { pts_ms: f.pts_ms, capture_us }, packets).await?;
                            if let Some(capture_us) = capture_us {
                                log::trace!(target: "vnt_webrtc::timing", "rtp={} capture_us={}",
                                    tracks[0].timestamp, capture_us);
                            }
                            if waiting {
                                waiting=false;
                                frame_timestamp=Some(tracks[0].timestamp);
                                control.send_text(json!({"op":"frame","revision":state.revision,"timestamp":frame_timestamp}).to_string()).await?;
                            }
                        }
                        _=>{}
                    }
                }
                Msg::AudioFrame(f) if tracks.len()>1=>tracks[1].write(MediaTime::Audio(f.timestamp_samples as u32),vec![f.data.into()]).await?,
                Msg::ClipboardText(t) if clipboard && t.text.len()<60000=>{control.send_text(json!({"op":"text","text":t.text}).to_string()).await?;}
                Msg::SessionEnd(end)=>anyhow::bail!("会话已结束：{}",end.reason),
                _=>{}
            }
        }
    }
}
fn startup_error(channel: &mut vnt_net::session::SessionChannel) -> anyhow::Error {
    match channel.recv().now_or_never() {
        Some(Ok(Some(Msg::Denied(denied)))) => anyhow::anyhow!(denied.reason),
        Some(Ok(Some(Msg::SessionEnd(end)))) => anyhow::anyhow!("会话已结束：{}", end.reason),
        Some(Err(error)) => error.into(),
        _ => anyhow::anyhow!("被控端在媒体初始化时关闭了会话"),
    }
}

struct ClosePeer(Arc<RTCPeerConnection>);
impl Drop for ClosePeer {
    fn drop(&mut self) {
        let pc = self.0.clone();
        tokio::spawn(async move {
            let _ = pc.close().await;
        });
    }
}
async fn negotiate(
    pc: &RTCPeerConnection,
    sid: &str,
    offer: RTCSessionDescription,
    output: &Tx,
) -> Result<()> {
    pc.set_remote_description(offer).await?;
    let answer = pc.create_answer(None).await?;
    let mut gathering = pc.gathering_complete_promise().await;
    pc.set_local_description(answer).await?;
    let _ = tokio::time::timeout(Duration::from_secs(8), gathering.recv()).await;
    let answer = pc.local_description().await.context("无法生成 SDP 应答")?;
    let lower = answer.sdp.to_ascii_lowercase();
    let codec = if lower.contains(" h265/90000") {
        "h265"
    } else {
        ensure!(lower.contains(" h264/90000"), "SDP 缺少兼容的视频编码");
        "h264"
    };
    output
        .send(json!({"op":"answer","sid":sid,"codec":codec,"sdp":answer}))
        .await?;
    Ok(())
}
struct BrowserBudget {
    limit: u32,
    kbps: u32,
    ceiling: u32,
    last_remb: Option<Instant>,
    slow_probe: Option<Instant>,
}

impl BrowserBudget {
    fn new(limit: u32, slow_start: bool) -> Self {
        let ceiling = if slow_start { limit.min(3_000) } else { limit };
        Self {
            limit,
            kbps: ceiling,
            ceiling,
            last_remb: None,
            slow_probe: slow_start.then(Instant::now),
        }
    }

    fn receiver_estimate(&mut self, kbps: u32, now: Instant) {
        self.last_remb = Some(now);
        let next = kbps.clamp(250, self.ceiling);
        // Honor cuts immediately. Group small increases so hardware encoders
        // don't rebuild for every incremental REMB update during recovery.
        if next < self.kbps || next == self.limit || next * 100 >= self.kbps * 105 {
            self.kbps = next;
        }
    }

    fn packet_loss(&mut self, permille: u32, now: Instant) {
        if permille > 30 {
            // Repeated REMB packets may still advertise the pre-loss rate. Keep
            // this cut across estimates so the next loss compounds it.
            self.kbps = (self.kbps * 8 / 10).max(250);
            self.ceiling = self.kbps;
        }
        if let Some(last) = &mut self.slow_probe {
            if permille != 0 {
                *last = now;
            }
            // Match the encoder's healthy interval before probing again.
            if now.duration_since(*last) < Duration::from_secs(5) {
                return;
            }
            *last = now;
        }
        if permille == 0 {
            self.ceiling = (self.ceiling + 250).min(self.limit);
        }
        if permille <= 30
            && self
                .last_remb
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(2))
        {
            self.kbps = (self.kbps + 250).min(self.ceiling);
        }
    }

    fn message(&self) -> Msg {
        Msg::TransportEstimate(pb::TransportEstimate {
            video_kbps: self.kbps,
            video_peak_kbps: self.kbps,
            video_full_rate_kbps: self.limit,
        })
    }
}

// RTP loss counts packets, not frames. Only a complete interval without a
// missing packet can supply the zero-loss sample used for quality recovery.
fn browser_feedback(cmd: &Value, state: &pb::ScreensState, sequence: u64) -> Option<Msg> {
    if cmd["revision"].as_u64()? != state.revision || cmd["loss"].as_u64()? != 0 {
        return None;
    }
    let screen = state
        .screens
        .iter()
        .find(|s| s.stream_id == state.active_stream_id && s.available)?;
    let report = pb::LinkFeedback {
        sequence,
        interval_ms: number(&cmd["intervalMs"]),
        received_frames: number(&cmd["frames"]),
        received_bytes: cmd["bytes"].as_u64()?,
        rtt_ms: Some(cmd["rttMs"].as_u64()?.try_into().ok()?),
        ..Default::default()
    };
    if report.received_frames == 0
        || report.received_bytes == 0
        || report.interval_ms > 1500
        || !vnt_proto::validation::valid_link_feedback(&report)
    {
        return None;
    }
    Some(screen::wrap(
        screen.stream_id,
        screen.generation,
        Msg::LinkFeedback(report),
    ))
}

fn browser_input(
    m: &Value,
    state: &pb::ScreensState,
    view_only: bool,
    clipboard: bool,
    last: &mut u64,
) -> Vec<Msg> {
    use pb::input_event::Ev;
    if m["revision"].as_u64() != Some(state.revision) {
        return vec![];
    }
    let op = m["op"].as_str().unwrap_or_default();
    if op == "select" || (op == "display" && !view_only) {
        return vec![Msg::ScreenCommand(pb::ScreenCommand {
            action: if op == "select" { 0 } else { 2 },
            stream_id: number(&m["id"]),
            revision: state.revision,
            virtual_display: serde_json::from_value(m["options"].clone()).ok(),
        })];
    }
    if view_only {
        return vec![];
    }
    let Some(s) = state
        .screens
        .iter()
        .find(|s| s.stream_id == state.active_stream_id && s.available)
    else {
        return vec![];
    };
    let wrap = |msg| {
        let Msg::ScreenPacket(mut p) = screen::wrap(s.stream_id, s.generation, msg) else {
            unreachable!()
        };
        p.revision = state.revision;
        Msg::ScreenPacket(p)
    };
    let input = |ev| {
        wrap(Msg::InputEvent(pb::InputEvent {
            ev: Some(ev),
            order: None,
        }))
    };
    let down = m["down"] == true;
    let mut out = vec![];
    if matches!(op, "move" | "button" | "wheel") {
        let seq = m["seq"].as_u64().unwrap_or(0);
        if seq <= *last && op == "move" {
            return out;
        }
        *last = (*last).max(seq);
        let pos = |k: &str| m[k].as_f64().unwrap_or(0.).clamp(0., 1.) as f32;
        out.push(input(Ev::MouseMove(pb::MouseMove {
            x: pos("x"),
            y: pos("y"),
        })));
    }
    match op {
        "key" => {
            let k = number(&m["key"]);
            if k <= 511 && k & 255 != 0 {
                out.push(input(Ev::Key(pb::KeyEvent {
                    scancode: k & 255,
                    extended: k > 255,
                    down,
                })));
            }
        }
        "button" => out.push(input(Ev::MouseButton(pb::MouseButtonEvent {
            button: number(&m["button"]) as i32,
            down,
        }))),
        "wheel" => {
            let axis = |k: &str| m[k].as_f64().unwrap_or(0.).clamp(-100., 100.) as f32;
            out.push(input(Ev::Wheel(pb::WheelEvent {
                dx: axis("dx"),
                dy: axis("dy"),
            })));
        }
        "heartbeat" => out.push(input(Ev::Heartbeat(Default::default()))),
        "reset" => out.push(wrap(Msg::ResetInput(Default::default()))),
        "paste" if clipboard => {
            if let Some(text) = m["text"]
                .as_str()
                .filter(|s| vnt_proto::validation::valid_clipboard_text(s))
            {
                out.push(wrap(Msg::ClipboardPaste(pb::ClipboardPaste {
                    request_id: 1,
                    text: text.into(),
                    files: None,
                })));
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
#[path = "peer_recovery_tests.rs"]
mod recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_round_trip_starts_bounded_and_probes_after_clean_windows() {
        let mut budget = BrowserBudget::new(15_000, true);
        let start = Instant::now();
        assert_eq!(budget.kbps, 3_000);
        assert_eq!(BrowserBudget::new(1_000, true).kbps, 1_000);
        for second in 0..5 {
            let now = start + Duration::from_secs(second);
            budget.packet_loss(0, now);
            budget.receiver_estimate(15_000, now);
            assert_eq!(budget.kbps, 3_000);
        }
        budget.packet_loss(0, start + Duration::from_secs(5));
        budget.receiver_estimate(15_000, start + Duration::from_secs(5));
        assert_eq!(budget.kbps, 3_250);
        budget.packet_loss(120, start + Duration::from_secs(6));
        budget.receiver_estimate(15_000, start + Duration::from_secs(7));
        assert_eq!(budget.kbps, 2_600);
        budget.packet_loss(0, start + Duration::from_secs(10));
        assert_eq!(budget.kbps, 2_600);
        budget.packet_loss(0, start + Duration::from_secs(11));
        assert_eq!(budget.kbps, 2_850);
    }

    #[test]
    fn repeated_remb_cannot_cancel_consecutive_loss_cuts() {
        let mut budget = BrowserBudget::new(15_000, false);
        let start = Instant::now();
        budget.receiver_estimate(11_563, start);
        for (second, expected) in [9_250, 7_400, 5_920, 4_736].into_iter().enumerate() {
            let now = start + Duration::from_secs(second as u64);
            budget.packet_loss(160, now);
            for _ in 0..240 {
                budget.receiver_estimate(11_563, now);
            }
            assert_eq!(budget.kbps, expected);
        }
        let now = start + Duration::from_secs(4);
        budget.packet_loss(10, now);
        budget.receiver_estimate(15_000, now);
        assert_eq!(budget.kbps, 4_736);
        budget.packet_loss(0, now + Duration::from_secs(1));
        budget.receiver_estimate(15_000, now + Duration::from_secs(1));
        assert_eq!(budget.kbps, 4_986);
        budget.receiver_estimate(3_000, now + Duration::from_secs(1));
        assert_eq!(budget.kbps, 3_000);
    }

    #[test]
    fn clean_packet_reports_respect_fresh_receiver_estimates() {
        let mut budget = BrowserBudget::new(15_000, false);
        let start = Instant::now();
        budget.receiver_estimate(11_832, start);
        budget.packet_loss(0, start + Duration::from_secs(1));
        assert_eq!(budget.kbps, 11_832);
        budget.receiver_estimate(11_916, start + Duration::from_secs(1));
        assert_eq!(budget.kbps, 11_832);
        budget.receiver_estimate(12_500, start + Duration::from_secs(2));
        assert_eq!(budget.kbps, 12_500);
        budget.packet_loss(100, start + Duration::from_secs(2));
        assert_eq!(budget.kbps, 10_000);
        budget.packet_loss(0, start + Duration::from_secs(4));
        assert_eq!(budget.kbps, 10_250);
        budget.receiver_estimate(250, start + Duration::from_secs(5));
        budget.packet_loss(200, start + Duration::from_secs(6));
        assert_eq!(budget.kbps, 250);
        budget.receiver_estimate(20_000, start + Duration::from_secs(7));
        assert_eq!(budget.kbps, 250);
        for second in 8..=66 {
            let now = start + Duration::from_secs(second);
            budget.packet_loss(0, now);
            budget.receiver_estimate(20_000, now);
        }
        assert_eq!(budget.kbps, 15_000);
    }

    #[test]
    fn a_clean_browser_window_only_reaches_the_current_screen() {
        let mut state = pb::ScreensState {
            revision: 3,
            active_stream_id: 2,
            ..Default::default()
        };
        state.screens.push(Default::default());
        let active = &mut state.screens[0];
        active.stream_id = 2;
        active.generation = 8;
        active.available = true;
        let sample = json!({
            "revision":3,"loss":0,"intervalMs":1001,"frames":60,"bytes":950000,"rttMs":3
        });
        let Some(Msg::ScreenPacket(packet)) = browser_feedback(&sample, &state, 7) else {
            panic!("missing screen feedback")
        };
        assert_eq!((packet.stream_id, packet.generation), (2, 8));
        let Some(Msg::LinkFeedback(report)) = screen::unwrap(&packet) else {
            panic!("missing link report")
        };
        assert_eq!((report.sequence, report.rtt_ms), (7, Some(3)));
        assert_eq!(
            (report.received_frames, report.received_bytes),
            (60, 950000)
        );
        assert!(browser_feedback(&json!({"revision":3,"loss":0}), &state, 8).is_none());
        for (field, value) in [
            ("revision", 2),
            ("loss", 1),
            ("frames", 0),
            ("frames", 200),
            ("bytes", 0),
            ("rttMs", 60001),
            ("intervalMs", 1600),
        ] {
            let mut invalid = sample.clone();
            invalid[field] = json!(value);
            assert!(browser_feedback(&invalid, &state, 8).is_none(), "{field}");
        }
        state.screens[0].available = false;
        assert!(browser_feedback(&sample, &state, 8).is_none());
    }

    #[test]
    fn independent_cursor_requires_an_explicit_offer() {
        for offered in [Value::Null, json!(false), json!(true)] {
            let request = hello(&json!({"cursor":offered}), true, false);
            assert_eq!(
                request.capabilities & vnt_proto::CAP_CURSOR != 0,
                offered == true
            );
            assert!(request.view_only);
        }
    }

    #[test]
    fn chooses_the_highest_compatible_main_level_and_keeps_its_payload_type() {
        let sdp = "a=rtpmap:49 H265/90000\r\na=fmtp:49 profile-id=2;level-id=180\r\n\
                   a=rtpmap:51 H265/90000\r\na=fmtp:51 profile-id=1;level-id=93\r\n\
                   a=rtpmap:53 H265/90000\r\na=fmtp:53 level-id=153;profile-id=1\r\n\
                   a=rtpmap:55 H265/90000\r\na=fmtp:55 sprop-max-don-diff=1;level-id=180";
        let (format, _) = codec(sdp, true).unwrap();
        assert_eq!(format.payload_type, 53);
        assert_eq!(format.capability.sdp_fmtp_line, "level-id=153;profile-id=1");
    }

    #[tokio::test]
    async fn rejected_session_preserves_the_encoder_failure_when_the_host_exits() {
        let (mut viewer, mut host) = vnt_net::session::local_pair();
        host.send_owned(Msg::Denied(pb::Denied {
            reason: "HEVC 需要硬件编码".into(),
        }))
        .await
        .unwrap();
        drop(host);
        assert_eq!(startup_error(&mut viewer).to_string(), "HEVC 需要硬件编码");
    }
}
