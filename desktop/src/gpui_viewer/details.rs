use super::{control, route_id, Viewer};
use gpui::{prelude::*, *};
use serde_json::{json, Value};
use vnt_proto::{pb::VideoFormat, Transport};

pub(super) fn transport_label(transport: Transport, traffic: &Value) -> &'static str {
    match transport {
        Transport::Vnt => {
            let route = &traffic["route"];
            match (route["download"].as_str(), route["upload"].as_str()) {
                (Some("p2p"), Some("relay")) => "VNT · ↓ P2P ↑ 中继",
                (Some("relay"), Some("p2p")) => "VNT · ↓ 中继 ↑ P2P",
                (Some("p2p"), _) | (_, Some("p2p")) => "VNT · P2P 直连",
                (Some("relay"), _) | (_, Some("relay")) => "VNT · 中继",
                _ => "VNT · 路径检测中",
            }
        }
        Transport::Quic => "QUIC 直连",
        Transport::Tcp => "纯 TCP",
        Transport::Hybrid => "TCP / UDP 混合",
    }
}

pub(super) fn video_format(format: i32) -> &'static str {
    match VideoFormat::try_from(format) {
        Ok(VideoFormat::VideoYuv4448) => "SDR · 4:4:4",
        Ok(VideoFormat::VideoHdr42010) => "HDR · 4:2:0",
        Ok(VideoFormat::VideoHdr44410) => "HDR · 4:4:4",
        _ => "SDR · 4:2:0",
    }
}

const STAGES: &[(&str, &str)] = &[
    ("capture", "采集"),
    ("captureToEncode", "等待编码"),
    ("encode", "编码"),
    ("sendQueue", "发送排队"),
    ("firstPacketSendWait", "首包发送等待"),
    ("network", "网络传输估计"),
    ("reassembly", "接收重组"),
    ("decodeQueue", "等待解码"),
    ("decode", "解码"),
    ("displayWait", "等待显示"),
    ("submit", "绘制提交"),
    ("receiveToSubmit", "接收到提交"),
    ("captureToSubmit", "采集到提交"),
];

impl Viewer {
    pub(super) fn sample_diagnostics(&mut self) {
        let telemetry = self.telemetry.lock().unwrap();
        let render = self.render.borrow();
        let renderer = render.video.as_ref().map(|video| &video.renderer);
        let snapshots = renderer.map_or_else(Vec::new, |renderer| renderer.snapshot());
        let stream_message = |kind| {
            snapshots
                .iter()
                .find(|value| value["type"] == kind && value["streamId"] == render.stream)
        };
        let screen = self
            .screens
            .iter()
            .find(|screen| screen.stream_id == render.stream);
        self.diagnostics = json!({
            "recordedAtUs": vnt_proto::transport::now_us(),
            "transport": self.info.as_ref().map(|info| info.transport),
            "stream": self.route.map(route_id),
            "screen": screen.map(crate::client::screens::info),
            "submittedFps": self.fps,
            "renderer": renderer.and_then(|renderer| renderer.window_stats(render.stream)),
            "format": stream_message("streamInfo"),
            "desktop": stream_message("desktopState"),
            "network": stream_message("screenStats").or_else(|| telemetry.get("client://stats")),
            "rttMs": telemetry.get("client://stats").and_then(|value| value["rttMs"].as_u64()),
            "traffic": telemetry.get("client://traffic"),
            "fec": telemetry.get("client://fec"),
            "audio": telemetry.get("client://audio"),
            "input": stream_message("inputStats").map(|message| &message["stats"]),
        });
        super::DIAGNOSTICS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(self.label.clone(), self.diagnostics.clone());
    }

    fn export_diagnostics(&mut self, cx: &mut Context<Self>) {
        self.sample_diagnostics();
        let data = serde_json::to_vec_pretty(&self.diagnostics).expect("serializable diagnostics");
        let directory = dirs::download_dir().unwrap_or_else(std::env::temp_dir);
        let runtime = tokio::runtime::Handle::current();
        let path = cx.prompt_for_new_path(&directory, Some("vnt-performance.json"));
        cx.spawn(async move |view, cx| {
            let error = match path.await {
                Ok(Ok(Some(path))) => runtime
                    .spawn_blocking(move || std::fs::write(path, data))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result.map_err(|error| error.to_string()))
                    .err(),
                Ok(Err(error)) => Some(error.to_string()),
                _ => None,
            };
            let _ = view.update(cx, |view, cx| {
                view.diagnostics_error = error;
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(target_os = "macos")]
    pub(super) fn clipboard_offer(&self) -> Option<(String, u32)> {
        let info = self.info.as_ref().filter(|info| !info.view_only)?;
        let key = info.clipboard_connection_id.parse().ok()?;
        let offer = self.app.state.as_ref().clipboard.file_offer(key)?;
        Some((info.clipboard_connection_id.clone(), offer.offer_id))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn save_clipboard_files(
        &mut self,
        connection: String,
        offer: u32,
        cx: &mut Context<Self>,
    ) {
        self.release();
        let app = self.app.clone();
        let result = tokio::task::spawn(async move {
            crate::commands::clipboard_save_files(&app.state, connection, offer).await
        });
        cx.spawn(async move |view, cx| {
            let error = match result.await {
                Ok(result) => result.err(),
                Err(error) => Some(error.to_string()),
            };
            let _ = view.update(cx, |view, cx| {
                view.clipboard_message = error.unwrap_or_default();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn details_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let data = &self.diagnostics;
        let mut rows = Vec::new();
        let mut row = |label, value: Option<String>| {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                rows.push((label, value));
            }
        };
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let ms = |value: &Value| value.as_f64().map(|value| format!("{value:.2} ms"));
        let percent = |value: &Value| value.as_f64().map(|value| format!("{:.1}%", value / 10.));
        let pair = |fps: &Value, rate: &Value| {
            Some(format!("{} fps · {} kbps", fps.as_u64()?, rate.as_u64()?))
        };

        let network = &data["network"];
        let renderer = &data["renderer"];
        let audio = &data["audio"];
        if let Some(info) = &self.info {
            row(
                "传输方式",
                Some(transport_label(info.transport, &data["traffic"]).into()),
            );
            row(
                "控制权限",
                Some(
                    if info.view_only {
                        "仅观看"
                    } else {
                        "键鼠控制"
                    }
                    .into(),
                ),
            );
            row(
                "自适应 FEC",
                Some(
                    if info.fec_enabled {
                        "已启用"
                    } else if info.fec_reason.is_empty() {
                        "未启用"
                    } else {
                        &info.fec_reason
                    }
                    .into(),
                ),
            );
            if info.fec_enabled {
                row("FEC 冗余目标", percent(&data["fec"]["ratioPermille"]));
                row("原始丢包率", percent(&data["fec"]["rawLossPermille"]));
                row(
                    "FEC 已恢复",
                    data["fec"]["recovered"]
                        .as_u64()
                        .map(|n| format!("{n} 个数据片")),
                );
            }
            row(
                "系统声音",
                if audio["available"] == true {
                    Some("Opus · 48 kHz · 64 kbps".into())
                } else {
                    text(&audio["reason"]).or_else(|| Some(info.audio_reason.clone()))
                },
            );
            row("音频缓冲", ms(&audio["bufferMs"]));
            row(
                "编码器",
                text(&network["encoder"]["name"]).or_else(|| Some(info.encoder_name.clone())),
            );
            row("编码回退", text(&network["encoder"]["fallbackReason"]));
            row("分辨率调整", Some(info.resolution_reason.clone()));
        }
        let stream = if data["format"].is_object() {
            &data["format"]
        } else {
            &data["screen"]
        };
        row(
            "实际视频格式",
            stream["videoFormat"]
                .as_i64()
                .map(|n| video_format(n as i32).into()),
        );
        row("格式回退", text(&stream["videoFormatReason"]));
        row(
            "分辨率",
            stream["width"]
                .as_u64()
                .zip(stream["height"].as_u64())
                .map(|(width, height)| {
                    format!(
                        "{width} × {height} @ {} fps",
                        stream["fps"].as_u64().unwrap_or_default()
                    )
                }),
        );
        row(
            "本机解码器",
            text(&renderer["decoderName"])
                .map(|name| {
                    format!(
                        "{name} · {}",
                        if renderer["hardwareDecode"] == true {
                            "硬解"
                        } else {
                            "软解"
                        }
                    )
                })
                .or_else(|| Some("初始化中".into())),
        );
        row("解码状态", text(&renderer["reason"]));
        row(
            "目标",
            pair(&network["targetFps"], &network["targetBitrateKbps"]),
        );
        row(
            "已应用",
            pair(&network["appliedFps"], &network["appliedBitrateKbps"]),
        );
        row(
            "传输预算",
            network["transportBudgetKbps"]
                .as_u64()
                .map(|kbps| format!("{kbps} kbps"))
                .or_else(|| Some("暂无估计".into())),
        );
        row("预算年龄", ms(&network["transportBudgetAgeMs"]));
        row("码率控制", text(&network["rateControlReason"]));
        row(
            "统计年龄",
            network["clientReceivedAtUs"].as_u64().map(|received| {
                format!(
                    "{} ms",
                    vnt_proto::transport::now_us().saturating_sub(received) / 1000
                )
            }),
        );
        row(
            "编码 GPU 路径能力",
            network["encoder"]["gpuTransform"].as_bool().map(|enabled| {
                if enabled {
                    "可用".into()
                } else {
                    "不可用".into()
                }
            }),
        );
        row(
            "主机编码队列 / 丢弃",
            network["encoder"]["inputQueueDepth"]
                .as_u64()
                .zip(network["encoder"]["inputDrops"].as_u64())
                .map(|(depth, drops)| format!("{depth} 帧等待 / 本实例累计 {drops} 帧")),
        );
        row(
            "实际发送",
            pair(&network["serverFps"], &network["serverBitrateKbps"]),
        );
        row("提交帧率", Some(format!("{} fps", self.fps)));
        row("RTT", ms(&data["rttMs"]));
        row("完整帧丢失率", percent(&network["lossPermille"]));
        row(
            "帧反馈样本",
            network["feedbackReceivedFrames"]
                .as_u64()
                .zip(network["feedbackLostFrames"].as_u64())
                .zip(network["feedbackIntervalMs"].as_u64())
                .zip(network["feedbackAgeMs"].as_u64())
                .map(|(((received, lost), interval), age)| {
                    format!("{received} 收 / {lost} 丢 · {interval} ms 窗口 · {age} ms 前")
                }),
        );
        row("抓屏耗时", ms(&network["captureMs"]));
        row("编码耗时", ms(&network["encodeMs"]));
        row("解码耗时", ms(&renderer["decodeMs"]));
        row("等待提交", ms(&renderer["pendingMs"]));
        row("绘制提交耗时", ms(&renderer["submitMs"]));
        row(
            "GPU 绘制耗时",
            ms(&renderer["gpuMs"]).or_else(|| Some("暂无 GPU 时间戳".into())),
        );
        row("缓冲", ms(&renderer["lagMs"]));
        row("收包至提交 P95", ms(&renderer["p95Ms"]));

        let pipeline = &renderer["pipeline"];
        let latency = &pipeline["stages"];
        let mut body = div()
            .flex()
            .flex_col()
            .gap_1()
            .children(rows.into_iter().map(|(label, value)| {
                div()
                    .flex()
                    .justify_between()
                    .gap_3()
                    .child(div().flex_shrink_0().text_color(rgb(0xbac5d6)).child(label))
                    .child(div().text_right().child(value))
            }));
        if latency.is_object() {
            body = body
                .child(div().mt_2().child("分段延迟（ms） · P50 / P90 / P99"))
                .children(STAGES.iter().filter_map(|(key, label)| {
                    let sample = &latency[*key];
                    Some(
                        div()
                            .flex()
                            .justify_between()
                            .gap_2()
                            .child(*label)
                            .child(format!(
                                "{:.1} / {:.1} / {:.1}",
                                sample["p50_ms"].as_f64()?,
                                sample["p90_ms"].as_f64()?,
                                sample["p99_ms"].as_f64()?
                            )),
                    )
                }));
            if let Some(error) = pipeline["clockErrorUs"].as_f64() {
                body = body.child(format!("时钟误差 ±{:.2} ms", error / 1000.));
            }
            body = body.child(format!(
                "提交卡顿 {} 次 · 等待显示时间戳",
                pipeline["stalls"].as_u64().unwrap_or_default()
            ));
            if let Some(drops) = pipeline["drops"].as_object() {
                body = body.children(
                    drops
                        .iter()
                        .map(|(reason, count)| div().child(format!("{reason} · {count}"))),
                );
            }
        }
        let input = &data["input"];
        for (key, label) in [
            ("execution", "输入执行 P99"),
            ("dispatchQueue", "输入排队 P99"),
            ("acknowledgement", "输入回执 P99"),
        ] {
            if let Some(value) = ms(&input[key]["p99_ms"]) {
                body = body.child(format!("{label} · {value}"));
            }
        }
        let panel = div()
            .id("connection-details")
            .absolute()
            .top(px(48.))
            .right(px(12.))
            .w(px(352.))
            .max_h((window.viewport_size().height - px(60.)).max(px(120.)))
            .overflow_y_scroll()
            .occlude()
            .rounded_lg()
            .border_1()
            .border_color(rgba(0x7b889959))
            .bg(rgba(0x151922da))
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .on_mouse_move(cx.listener(|view, _, _, _| view.release()))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child("连接详情")
                    .child(control(
                        "close-details",
                        "×",
                        cx.listener(|view, _, _, cx| {
                            view.details = false;
                            cx.notify();
                        }),
                    )),
            )
            .child(body)
            .child(control(
                "export-diagnostics",
                "导出性能统计",
                cx.listener(|view, _, _, cx| view.export_diagnostics(cx)),
            ))
            .when_some(self.diagnostics_error.clone(), |panel, error| {
                panel.child(error)
            });
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::{json, transport_label, Transport, Value};

    #[test]
    fn route_labels_follow_live_traffic_in_both_directions() {
        let mut traffic = Value::Null;
        assert_eq!(
            transport_label(Transport::Vnt, &traffic),
            "VNT · 路径检测中"
        );
        traffic = json!({"route":{"download":"relay","upload":"relay"}});
        assert_eq!(transport_label(Transport::Vnt, &traffic), "VNT · 中继");
        traffic["route"]["download"] = "p2p".into();
        assert_eq!(
            transport_label(Transport::Vnt, &traffic),
            "VNT · ↓ P2P ↑ 中继"
        );
        traffic["route"]["upload"] = "p2p".into();
        assert_eq!(transport_label(Transport::Vnt, &traffic), "VNT · P2P 直连");
        assert_eq!(transport_label(Transport::Quic, &traffic), "QUIC 直连");
    }
}
