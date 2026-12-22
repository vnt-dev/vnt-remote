use std::sync::{Arc, Mutex};
use vnt_proto::{control::ControlMessage as Msg, pb, screen};

pub type State = Arc<Mutex<pb::ScreensState>>;

pub fn stats(stream_id: u32, generation: u32, stats: &pb::StatsReport) -> serde_json::Value {
    let encoder = stats.encoder.as_ref().map(|e| {
        serde_json::json!({"name": e.name, "hardware": e.hardware, "fallbackReason": e.fallback_reason,
            "gpuTransform":e.gpu_transform,"inputQueueDepth":e.input_queue_depth,"inputDrops":e.input_drops})
    });
    serde_json::json!({"type":"screenStats","streamId":stream_id,"generation":generation,
        "serverFps":stats.fps,"serverBitrateKbps":stats.bitrate_kbps,
        "captureMs":stats.capture_ms,"encodeMs":stats.encode_ms,
        "targetFps":stats.target_fps,"targetBitrateKbps":stats.target_bitrate_kbps,
        "appliedFps":stats.applied_fps,"appliedBitrateKbps":stats.applied_bitrate_kbps,
        "lossPermille":stats.loss_permille,"encoder":encoder,
        "transportBudgetKbps":(stats.transport_budget_kbps > 0).then_some(stats.transport_budget_kbps),
        "transportBudgetAgeMs":stats.transport_budget_age_ms,
        "clientReceivedAtUs":vnt_proto::transport::now_us(),
        "rateControlReason":stats.rate_control_reason,
        "feedbackReceivedFrames":stats.feedback_received_frames,
        "feedbackLostFrames":stats.feedback_lost_frames,
        "feedbackIntervalMs":stats.feedback_interval_ms,
        "feedbackAgeMs":stats.feedback_age_ms})
}

pub fn info(info: &pb::ScreenInfo) -> serde_json::Value {
    serde_json::json!({"streamId":info.stream_id,"name":info.name,"width":info.width,"height":info.height,
        "fps":info.fps,"codec":vnt_proto::Codec::from_proto(info.codec()).map(|c|c.as_str()).unwrap_or("h264"),
        "hardware":info.hardware,"available":info.available,"reason":info.reason,"generation":info.generation,"videoFormat":info.video_format,"videoFormatReason":info.video_format_reason,"epoch":info.epoch})
}

pub fn json(state: &pb::ScreensState) -> serde_json::Value {
    serde_json::json!({"type":"screensState","revision":state.revision,"activeStreamId":state.active_stream_id,
        "screens":state.screens.iter().map(info).collect::<Vec<_>>()})
}

pub fn input(state: &State, msg: Msg, requested: Option<(u32, u32, u64)>) -> Option<Msg> {
    let state = state.lock().unwrap();
    let target = state
        .screens
        .iter()
        .find(|s| s.stream_id == state.active_stream_id && s.available)?;
    let route = (target.stream_id, target.generation, state.revision);
    if requested.is_some_and(|requested| requested != route) {
        return None;
    }
    let Msg::ScreenPacket(mut packet) = screen::wrap(route.0, route.1, msg) else {
        unreachable!()
    };
    packet.revision = route.2;
    Some(Msg::ScreenPacket(packet))
}

pub fn cache_state(cache: &crate::bridge::StreamInfoCache, state: &pb::ScreensState) -> String {
    let mut cache = cache.lock().unwrap();
    let previous = cache
        .as_ref()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok());
    let mut value = json(state);
    if let Some(previous) = previous {
        value["streams"] = previous
            .get("streams")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        value["transportState"] = previous
            .get("transportState")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({"control":true,"files":true,"media":true}));
    }
    if let Some(streams) = value["streams"].as_object_mut() {
        streams.retain(|id, _| state.screens.iter().any(|s| s.stream_id.to_string() == *id));
    }
    let json = value.to_string();
    *cache = Some(json.clone());
    json
}

pub fn cache_stream(cache: &crate::bridge::StreamInfoCache, id: u32, message: serde_json::Value) {
    let mut cache = cache.lock().unwrap();
    if let Some(mut value) = cache
        .as_ref()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok())
    {
        if !value["streams"].is_object() {
            value["streams"] = serde_json::json!({});
        }
        let key = if message["type"] == "streamInfo" {
            "config"
        } else {
            "desktop"
        };
        value["streams"][id.to_string()][key] = message;
        *cache = Some(value.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn runtime_encoder_status_keeps_scope_and_optional_legacy_status() {
        let mut report = pb::StatsReport::default();
        assert!(stats(2, 3, &report)["encoder"].is_null());
        let legacy = stats(2, 3, &report);
        assert!(legacy["feedbackReceivedFrames"].is_null());
        assert!(legacy["feedbackLostFrames"].is_null());
        assert!(legacy["feedbackIntervalMs"].is_null());
        assert!(legacy["feedbackAgeMs"].is_null());
        report.encoder = Some(pb::EncoderStatus {
            name: "MF HEVC".into(),
            hardware: true,
            fallback_reason: "原生硬件编码不可用".into(),
            gpu_transform: Some(false),
            input_queue_depth: Some(1),
            input_drops: Some(2),
        });
        report.transport_budget_kbps = 6000;
        report.transport_budget_age_ms = Some(1250);
        report.rate_control_reason = "传输预算收缩".into();
        report.feedback_received_frames = Some(4);
        report.feedback_lost_frames = Some(2);
        report.feedback_interval_ms = Some(1200);
        report.feedback_age_ms = Some(750);
        let value = stats(2, 3, &report);
        assert_eq!(value["streamId"], 2);
        assert_eq!(value["generation"], 3);
        assert_eq!(value["encoder"]["name"], "MF HEVC");
        assert_eq!(value["encoder"]["hardware"], true);
        assert_eq!(value["encoder"]["fallbackReason"], "原生硬件编码不可用");
        assert_eq!(value["encoder"]["gpuTransform"], false);
        assert_eq!(value["encoder"]["inputQueueDepth"], 1);
        assert_eq!(value["encoder"]["inputDrops"], 2);
        assert!(value["clientReceivedAtUs"].as_u64().is_some());
        assert_eq!(value["transportBudgetKbps"], 6000);
        assert_eq!(value["transportBudgetAgeMs"], 1250);
        assert_eq!(value["rateControlReason"], "传输预算收缩");
        assert_eq!(value["feedbackReceivedFrames"], 4);
        assert_eq!(value["feedbackLostFrames"], 2);
        assert_eq!(value["feedbackIntervalMs"], 1200);
        assert_eq!(value["feedbackAgeMs"], 750);
    }
    #[test]
    fn input_rejects_stale_screen_generation_and_ownership_revision() {
        let state = Arc::new(Mutex::new(pb::ScreensState {
            active_stream_id: 2,
            revision: 7,
            screens: vec![pb::ScreenInfo {
                stream_id: 2,
                generation: 3,
                available: true,
                ..Default::default()
            }],
        }));
        let event = || {
            Msg::InputEvent(pb::InputEvent {
                order: None,
                ev: Some(pb::input_event::Ev::MouseMove(pb::MouseMove {
                    x: 0.5,
                    y: 0.5,
                })),
            })
        };
        assert!(input(&state, event(), Some((1, 3, 7))).is_none());
        assert!(input(&state, event(), Some((2, 2, 7))).is_none());
        assert!(input(&state, event(), Some((2, 3, 6))).is_none());
        let Some(Msg::ScreenPacket(packet)) = input(&state, event(), Some((2, 3, 7))) else {
            panic!("valid input rejected")
        };
        assert_eq!(
            (packet.stream_id, packet.generation, packet.revision),
            (2, 3, 7)
        );
    }
}
