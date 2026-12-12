//! Explicit two-machine smoke test; uses synthetic pixels and never injects input.
use std::{sync::Arc, time::Duration};

use futures_util::StreamExt;
use tokio_tungstenite::tungstenite::Message;
use vnt_remote_lib::{client, server, NoopEventSink};

fn clipboard() -> Arc<vnt_host::clipboard::ClipboardService> {
    vnt_host::clipboard::ClipboardService::with_writer(Arc::new(|_, _| {}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires explicit VNT_LAN_PORT and VNT_LAN_PASSWORD; serves for 120 seconds"]
async fn lan_synthetic_host() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let host = server::start_with_capture(
        Arc::new(NoopEventSink),
        server::ServerConfig {
            password: std::env::var("VNT_LAN_PASSWORD").unwrap(),
            port: std::env::var("VNT_LAN_PORT").unwrap().parse().unwrap(),
            monitor_index: 0,
            region: None,
            fps: 15,
            bitrate_kbps: 2000,
            hardware_encode: true,
            audio: false,
            view_only: true,
            synthetic: true,
            clipboard: clipboard(),
        },
        vnt_capture::SharedCapture::synthetic(320, 240),
    )
    .await
    .unwrap();
    eprintln!("LAN host ready on port {}", host.port);
    tokio::time::sleep(Duration::from_secs(120)).await;
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable LAN host and native GPU; TCP/UDP/FEC receive only"]
async fn lan_negotiation_and_video() {
    let gpu = vnt_render::gpu::Gpu::new().unwrap();
    let caps = vnt_render::probe(&gpu);
    eprintln!("actual decoder capabilities: {caps:?}");
    for (codec, chroma, hdr, fps) in [
        ("h264", "420", false, 30),
        ("hevc", "444", false, 60),
        ("hevc", "420", true, 90),
        ("hevc", "444", true, 144),
    ] {
        let cap = caps.iter().find(|cap| cap["codec"] == codec).unwrap();
        assert!(cap["software"] == true || cap["hardware"] == true);
        let hevc444 = codec == "hevc" && cap["hevc444"] == true;
        for (transport, fec) in [
            (vnt_proto::Transport::Tcp, false),
            (vnt_proto::Transport::Hybrid, false),
            (vnt_proto::Transport::Hybrid, true),
        ] {
            let params = client::ConnectParams {
                chroma_sampling: chroma.into(),
                hdr,
                hevc_hdr: cap["hevcHdr"] == true,
                hevc_hdr444: cap["hevcHdr444"] == true,
                hevc444,
                mouse_mode: "absolute".into(),
                server_config_id: None,
                server_node_id: None,
                server_network_code: None,
                color_depth: 24,
                show_wallpaper: true,
                drag_full_windows: false,
                fec_enabled: fec,
                resolution_mode: "none".into(),
                target_width: 0,
                target_height: 0,
                transport,
                host: std::env::var("VNT_LAN_HOST").unwrap(),
                port: std::env::var("VNT_LAN_PORT").unwrap().parse().unwrap(),
                password: std::env::var("VNT_LAN_PASSWORD").unwrap(),
                codecs: vec![codec.into()],
                encoder_mode: Default::default(),
                hardware_codecs: if cap["hardware"] == true {
                    vec![codec.into()]
                } else {
                    vec![]
                },
                fps,
                bitrate_kbps: 2000,
                clipboard_enabled: false,
                audio_enabled: false,
                audio_device_id: None,
            };
            let (peer, info) =
                client::connect_prepared(Arc::new(NoopEventSink), params, clipboard(), None)
                    .await
                    .unwrap();
            assert_eq!(info.codec, codec);
            assert_eq!(info.transport, transport);
            assert_eq!(info.fec_enabled, fec);
            assert!(info.view_only);
            if hdr && std::env::var_os("VNT_EXPECT_HDR").is_some() {
                assert!(
                    matches!(info.video_format, 2 | 3),
                    "{}",
                    info.video_format_reason
                );
                if chroma == "444" && std::env::var_os("VNT_EXPECT_HDR444").is_some() {
                    assert_eq!(info.video_format, 3);
                }
            }
            let (mut ws, _) = tokio_tungstenite::connect_async(format!(
                "ws://127.0.0.1:{}/?t={}",
                info.ws_port, info.token
            ))
            .await
            .unwrap();
            let mut configs = std::collections::HashMap::new();
            let mut frames = 0;
            let mut keyframes = 0;
            let mut last_stats = serde_json::Value::Null;
            let received = tokio::time::timeout(Duration::from_secs(12), async {
                while frames < 30 || keyframes == 0 {
                    match ws.next().await.unwrap().unwrap() {
                        Message::Text(text) => {
                            let message: serde_json::Value = serde_json::from_str(&text).unwrap();
                            if message["type"] == "screenStats" {
                                last_stats = message.clone();
                            }
                            let mut values = vec![&message];
                            if let Some(streams) = message["streams"].as_object() {
                                for stream in streams.values() {
                                    if let Some(fields) = stream.as_object() {
                                        values.extend(fields.values());
                                    }
                                }
                            }
                            for value in values {
                                if value["type"] == "streamInfo" {
                                    assert_eq!(value["codec"], codec);
                                    assert!(value["epoch"].as_u64().unwrap() > 0);
                                    let format = value["videoFormat"].as_u64().unwrap();
                                    if hdr && std::env::var_os("VNT_EXPECT_HDR").is_some() {
                                        assert!(
                                            matches!(format, 2 | 3),
                                            "HDR unexpectedly fell back: {value}"
                                        );
                                    }
                                    if hdr
                                        && chroma == "444"
                                        && std::env::var_os("VNT_EXPECT_HDR444").is_some()
                                    {
                                        assert_eq!(format, 3);
                                    }
                                    assert!(
                                        format == 0
                                            || (format == 1 && hevc444 && chroma == "444")
                                            || (format == 2 && hdr && cap["hevcHdr"] == true)
                                            || (format == 3
                                                && hdr
                                                && chroma == "444"
                                                && cap["hevcHdr444"] == true)
                                    );
                                    configs.insert(
                                        (
                                            value["streamId"].as_u64().unwrap(),
                                            value["generation"].as_u64().unwrap(),
                                        ),
                                        format,
                                    );
                                }
                            }
                        }
                        Message::Binary(bytes) => {
                            assert!(bytes.len() > 17);
                            let id = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as u64;
                            let generation =
                                u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as u64;
                            let format = configs
                                .get(&(id, generation))
                                .expect("configuration before video");
                            let len =
                                u32::from_be_bytes(bytes[13..17].try_into().unwrap()) as usize;
                            assert_eq!(len, bytes.len() - 17);
                            if bytes[8] != 0 {
                                keyframes += 1;
                                if codec == "hevc" {
                                    assert_eq!(
                                        vnt_codec::dependencies::is_hevc_444_8(&bytes[17..]),
                                        *format == 1
                                    );
                                    assert_eq!(
                                        vnt_codec::dependencies::is_hevc_hdr444(&bytes[17..]),
                                        *format == 3
                                    );
                                    assert_eq!(
                                        vnt_codec::dependencies::is_hevc_hdr10(&bytes[17..]),
                                        *format == 2
                                    );
                                }
                            }
                            frames += 1;
                        }
                        Message::Close(_) => panic!("video bridge closed"),
                        _ => {}
                    }
                }
            })
            .await;
            assert!(received.is_ok(), "LAN {codec} HDR={hdr} chroma={chroma} fps={fps} {transport:?} FEC={fec} timed out: frames={frames} keys={keyframes} stats={last_stats}");
            eprintln!("LAN {codec} HDR={hdr} chroma={chroma} fps={fps} {transport:?} FEC={fec}: frames={frames} keys={keyframes} formats={configs:?}");
            peer.disconnect();
            drop(ws);
        }
    }
}
