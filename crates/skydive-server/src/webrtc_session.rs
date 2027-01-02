use crate::{
    context::SessionContext,
    provider::{VisionProvider, VisionTurnInput},
    safety::{SafetyGate, SafetyVerdict},
    sampler::{SamplerConfig, VisualSampler},
};
use anyhow::Result;
use image::RgbImage;
use openh264::formats::YUVSource;
use serde::Serialize;
use skydive_proto::{ActionKind, DownlinkMsg, UplinkMsg, WindowFingerprint};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{watch, Mutex, Notify};
use tracing::{debug, info, warn};
use webrtc::{
    api::{
        interceptor_registry::register_default_interceptors,
        media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS},
        APIBuilder,
    },
    data_channel::RTCDataChannel,
    ice_transport::ice_server::RTCIceServer,
    interceptor::registry::Registry,
    peer_connection::{
        configuration::RTCConfiguration, sdp::session_description::RTCSessionDescription,
    },
    rtp::{codecs::h264::H264Packet, packetizer::Depacketizer},
};

#[derive(Debug, Default, Clone, Serialize)]
pub struct SessionMetrics {
    pub rtp_packets_received: u64,
    pub audio_rtp_packets_received: u64,
    pub vad_speech_events: u64,
    pub decoded_frames: u64,
    pub skipped_static_frames: u64,
    pub emitted_keyframes: u64,
    pub roi_crops_emitted: u64,
    pub actions_dispatched: u64,
    pub actions_acked: u64,
    pub actions_nacked: u64,
    pub tier1_escalations: u64,
    pub tier2_approved: u64,
    pub rollbacks_executed: u64,
    pub causal_waits_triggered: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverlayPoint {
    pub norm_x: f32,
    pub norm_y: f32,
    pub is_guide: bool,
    pub label: String,
}

/// 实时可观测性快照（供 Web 控制台展示最新 Global/ROI 画面、软件光标叠加层、账本与安全状态）
#[derive(Debug, Default, Clone, Serialize)]
pub struct DashboardSnapshot {
    pub session_id: String,
    pub provider: String,
    pub user_goal: String,
    pub active_window: String,
    pub metrics: SessionMetrics,
    pub latest_global_jpeg_b64: Option<String>,
    pub latest_roi_jpeg_b64: Option<String>,
    pub latest_roi_box: Option<(u32, u32, u32, u32)>,
    pub latest_overlay: Option<OverlayPoint>,
    pub ledger_lines: Vec<String>,
    pub frozen_confirm_reason: Option<String>,
}

#[derive(Clone)]
struct DecodedFrame {
    frame_id: u64,
    rgb: Arc<RgbImage>,
}

struct PendingConfirmation {
    seq: u64,
    kind: ActionKind,
    expected_win_id: Option<String>,
    rationale: String,
}

pub async fn handle_webrtc_offer(
    session_id: String,
    offer_sdp: String,
    provider: Arc<dyn VisionProvider>,
    sampler_cfg: SamplerConfig,
    metrics: Arc<Mutex<SessionMetrics>>,
    dashboard: Arc<Mutex<DashboardSnapshot>>,
) -> Result<String> {
    {
        let mut d = dashboard.lock().await;
        d.session_id = session_id.clone();
        d.provider = provider.name().to_string();
    }

    let mut m = MediaEngine::default();
    m.register_default_codecs()?;

    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut m)?;

    let api = APIBuilder::new()
        .with_media_engine(m)
        .with_interceptor_registry(registry)
        .build();

    let config = RTCConfiguration {
        ice_servers: vec![RTCIceServer {
            urls: vec![],
            ..Default::default()
        }],
        ..Default::default()
    };

    let pc = Arc::new(api.new_peer_connection(config).await?);

    // Drop-Oldest 单槽通道：解码线程只覆写最新帧，消费端永不积压旧图
    let (frame_tx, frame_rx) = watch::channel::<Option<DecodedFrame>>(None);
    let wake_notify = Arc::new(Notify::new());
    let force_next_keyframe = Arc::new(AtomicBool::new(true));
    let aborted = Arc::new(AtomicBool::new(false));
    let frozen_confirm: Arc<Mutex<Option<PendingConfirmation>>> = Arc::new(Mutex::new(None));
    // 因果门控：记录最后一次已下发但尚未确认/超时的动作序号与时间，防滞后连点
    let in_flight_gate: Arc<Mutex<Option<(u64, Instant)>>> = Arc::new(Mutex::new(None));
    let latest_meta: Arc<Mutex<(WindowFingerprint, u64)>> =
        Arc::new(Mutex::new((WindowFingerprint::default(), 0)));
    let ctx = Arc::new(Mutex::new(SessionContext::new(3)));
    let dc_holder: Arc<Mutex<Option<Arc<RTCDataChannel>>>> = Arc::new(Mutex::new(None));

    // 1. 绑定 H.264 视频轨接收与实时解码循环
    {
        let frame_tx = frame_tx.clone();
        let wake_notify = wake_notify.clone();
        let metrics = metrics.clone();
        let aborted = aborted.clone();
        pc.on_track(Box::new(move |track, _receiver, _transceiver| {
            let frame_tx = frame_tx.clone();
            let wake_notify = wake_notify.clone();
            let metrics = metrics.clone();
            let aborted = aborted.clone();
            Box::pin(async move {
                let codec = track.codec();
                info!(
                    "WebRTC track attached: mime={}, ssrc={}",
                    codec.capability.mime_type,
                    track.ssrc()
                );
                let mime_lower = codec.capability.mime_type.to_lowercase();
                if mime_lower == MIME_TYPE_OPUS.to_lowercase() {
                    tokio::spawn(async move {
                        while !aborted.load(Ordering::Relaxed) {
                            match track.read_rtp().await {
                                Ok(_) => {
                                    metrics.lock().await.audio_rtp_packets_received += 1;
                                }
                                Err(e) => {
                                    debug!("Audio track closed: {e}");
                                    break;
                                }
                            }
                        }
                    });
                    return;
                }
                if mime_lower != MIME_TYPE_H264.to_lowercase() {
                    warn!("Ignoring unsupported track: {}", codec.capability.mime_type);
                    return;
                }

                tokio::spawn(async move {
                    let mut decoder = match openh264::decoder::Decoder::new() {
                        Ok(d) => d,
                        Err(e) => {
                            warn!("Failed to initialize OpenH264 decoder: {e}");
                            return;
                        }
                    };
                    let mut depkt = H264Packet::default();
                    let mut access_unit: Vec<u8> = Vec::with_capacity(64 * 1024);
                    let mut frame_id = 0u64;

                    while !aborted.load(Ordering::Relaxed) {
                        match track.read_rtp().await {
                            Ok((rtp_pkt, _)) => {
                                {
                                    let mut m = metrics.lock().await;
                                    m.rtp_packets_received += 1;
                                }
                                if let Ok(payload) = depkt.depacketize(&rtp_pkt.payload) {
                                    if !payload.is_empty() {
                                        if !payload.starts_with(&[0, 0, 0, 1])
                                            && !payload.starts_with(&[0, 0, 1])
                                        {
                                            access_unit.extend_from_slice(&[0, 0, 0, 1]);
                                        }
                                        access_unit.extend_from_slice(&payload);
                                    }
                                }
                                if rtp_pkt.header.marker && !access_unit.is_empty() {
                                    if let Ok(Some(yuv)) = decoder.decode(&access_unit) {
                                        let (w, h) = yuv.dimensions();
                                        if w > 0 && h > 0 {
                                            let mut rgb_buf = vec![0u8; w * h * 3];
                                            yuv.write_rgb8(&mut rgb_buf);
                                            if let Some(rgb) =
                                                RgbImage::from_raw(w as u32, h as u32, rgb_buf)
                                            {
                                                frame_id += 1;
                                                {
                                                    let mut m = metrics.lock().await;
                                                    m.decoded_frames += 1;
                                                }
                                                let _ = frame_tx.send(Some(DecodedFrame {
                                                    frame_id,
                                                    rgb: Arc::new(rgb),
                                                }));
                                                wake_notify.notify_one();
                                            }
                                        }
                                    }
                                    access_unit.clear();
                                }
                            }
                            Err(e) => {
                                debug!("Video track closed: {e}");
                                break;
                            }
                        }
                    }
                });
            })
        }));
    }

    // 2. 绑定 DataChannel 双向控制信令
    {
        let dc_holder = dc_holder.clone();
        let ctx = ctx.clone();
        let latest_meta = latest_meta.clone();
        let wake_notify = wake_notify.clone();
        let force_next_keyframe = force_next_keyframe.clone();
        let aborted = aborted.clone();
        let frozen_confirm = frozen_confirm.clone();
        let in_flight_gate = in_flight_gate.clone();
        let metrics = metrics.clone();
        let dashboard = dashboard.clone();

        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let dc_holder = dc_holder.clone();
            let ctx = ctx.clone();
            let latest_meta = latest_meta.clone();
            let wake_notify = wake_notify.clone();
            let force_next_keyframe = force_next_keyframe.clone();
            let aborted = aborted.clone();
            let frozen_confirm = frozen_confirm.clone();
            let in_flight_gate = in_flight_gate.clone();
            let metrics = metrics.clone();
            let dashboard = dashboard.clone();

            Box::pin(async move {
                info!("DataChannel opened: {}", dc.label());
                *dc_holder.lock().await = Some(dc.clone());

                let dc_reply = dc.clone();
                dc.on_message(Box::new(move |msg| {
                    let ctx = ctx.clone();
                    let latest_meta = latest_meta.clone();
                    let wake_notify = wake_notify.clone();
                    let force_next_keyframe = force_next_keyframe.clone();
                    let aborted = aborted.clone();
                    let frozen_confirm = frozen_confirm.clone();
                    let in_flight_gate = in_flight_gate.clone();
                    let metrics = metrics.clone();
                    let dashboard = dashboard.clone();
                    let dc_reply = dc_reply.clone();

                    Box::pin(async move {
                        let Ok(text) = std::str::from_utf8(&msg.data) else {
                            return;
                        };
                        let Ok(uplink) = serde_json::from_str::<UplinkMsg>(text) else {
                            warn!("Invalid uplink JSON: {text}");
                            return;
                        };

                        match uplink {
                            UplinkMsg::UserIntent {
                                text,
                                barge_in,
                                last_ack_seq,
                            } => {
                                info!("UserIntent(barge_in={barge_in}, ack={last_ack_seq}): {text}");
                                let mut c = ctx.lock().await;
                                c.user_goal = text.clone();
                                if barge_in {
                                    let dropped = c.rollback_to_ack(
                                        last_ack_seq,
                                        format!("User barge-in redirected goal to: {text}"),
                                    );
                                    let rolled_to = c.last_ack_seq;
                                    drop(c);
                                    *frozen_confirm.lock().await = None;
                                    *in_flight_gate.lock().await = None;
                                    {
                                        let mut m = metrics.lock().await;
                                        m.rollbacks_executed += 1;
                                    }
                                    {
                                        let mut d = dashboard.lock().await;
                                        d.user_goal = text.clone();
                                        d.frozen_confirm_reason = None;
                                    }
                                    let _ = send_downlink(
                                        &dc_reply,
                                        &DownlinkMsg::RollbackAck {
                                            rolled_back_to_seq: rolled_to,
                                            dropped_count: dropped,
                                        },
                                    )
                                    .await;
                                } else {
                                    drop(c);
                                    dashboard.lock().await.user_goal = text.clone();
                                }
                                force_next_keyframe.store(true, Ordering::Relaxed);
                                wake_notify.notify_one();
                            }
                            UplinkMsg::FrameMeta {
                                last_applied_action_seq,
                                active_win,
                                ..
                            } => {
                                dashboard.lock().await.active_window = active_win.win_id.clone();
                                *latest_meta.lock().await = (active_win, last_applied_action_seq);
                                // 因果门控解除检查：如果端侧最新帧已包含在途动作结果，立刻唤醒推理
                                let mut gate = in_flight_gate.lock().await;
                                if let Some((pending_seq, _)) = *gate {
                                    if last_applied_action_seq >= pending_seq {
                                        *gate = None;
                                        wake_notify.notify_one();
                                    }
                                }
                            }
                            UplinkMsg::ActionAck { seq, dry_run, .. } => {
                                debug!("ActionAck seq={seq} dry_run={dry_run}");
                                ctx.lock().await.mark_acked(seq);
                                {
                                    let mut gate = in_flight_gate.lock().await;
                                    if let Some((pending_seq, _)) = *gate {
                                        if seq >= pending_seq {
                                            *gate = None;
                                        }
                                    }
                                }
                                metrics.lock().await.actions_acked += 1;
                                wake_notify.notify_one();
                            }
                            UplinkMsg::ActionNack {
                                seq,
                                reason,
                                actual_win_id,
                            } => {
                                warn!("ActionNack seq={seq} reason={reason:?} actual={actual_win_id}");
                                *in_flight_gate.lock().await = None;
                                let mut c = ctx.lock().await;
                                let last_ok = c.last_ack_seq;
                                let dropped = c.rollback_to_ack(
                                    last_ok,
                                    format!(
                                        "Action #{seq} dropped by client fence ({reason:?}), current window: {actual_win_id}"
                                    ),
                                );
                                drop(c);
                                {
                                    let mut m = metrics.lock().await;
                                    m.actions_nacked += 1;
                                    m.rollbacks_executed += 1;
                                }
                                let _ = send_downlink(
                                    &dc_reply,
                                    &DownlinkMsg::RollbackAck {
                                        rolled_back_to_seq: last_ok,
                                        dropped_count: dropped,
                                    },
                                )
                                .await;
                                force_next_keyframe.store(true, Ordering::Relaxed);
                                wake_notify.notify_one();
                            }
                            UplinkMsg::ConfirmDecision { seq, approved } => {
                                let pending = frozen_confirm.lock().await.take();
                                dashboard.lock().await.frozen_confirm_reason = None;
                                if let Some(p) = pending {
                                    if p.seq == seq && approved {
                                        info!("Tier 2 approved by human for seq={seq}");
                                        metrics.lock().await.tier2_approved += 1;
                                        *in_flight_gate.lock().await = Some((p.seq, Instant::now()));
                                        let _ = send_downlink(
                                            &dc_reply,
                                            &DownlinkMsg::ActionCommand {
                                                seq: p.seq,
                                                expected_win_id: p.expected_win_id,
                                                kind: p.kind,
                                                rationale: p.rationale,
                                            },
                                        )
                                        .await;
                                        metrics.lock().await.actions_dispatched += 1;
                                    } else {
                                        info!("Tier 2 rejected by human for seq={seq}");
                                        let mut c = ctx.lock().await;
                                        let last_ok = c.last_ack_seq;
                                        let _ = c.rollback_to_ack(last_ok, format!("Human rejected high-risk action #{seq}"));
                                    }
                                }
                            }
                            UplinkMsg::AudioVad {
                                speaking,
                                rms_db,
                                ..
                            } => {
                                if speaking {
                                    debug!("AudioVad speaking=true rms={rms_db:.1}dB -> forcing keyframe");
                                    metrics.lock().await.vad_speech_events += 1;
                                    force_next_keyframe.store(true, Ordering::Relaxed);
                                    wake_notify.notify_one();
                                }
                            }
                            UplinkMsg::SessionAbort { reason } => {
                                warn!("Session aborted by client: {reason}");
                                aborted.store(true, Ordering::Relaxed);
                                wake_notify.notify_one();
                            }
                        }
                    })
                }));
            })
        }));
    }

    // 3. 启动云端推理与安全门控主循环
    {
        let mut frame_rx = frame_rx.clone();
        let wake_notify = wake_notify.clone();
        let force_next_keyframe = force_next_keyframe.clone();
        let aborted = aborted.clone();
        let frozen_confirm = frozen_confirm.clone();
        let in_flight_gate = in_flight_gate.clone();
        let latest_meta = latest_meta.clone();
        let ctx = ctx.clone();
        let dc_holder = dc_holder.clone();
        let metrics = metrics.clone();
        let dashboard = dashboard.clone();
        let pc_keepalive = pc.clone();

        tokio::spawn(async move {
            let _pc_guard = pc_keepalive;
            let min_interval = Duration::from_millis(sampler_cfg.min_turn_interval_ms);
            let mut sampler = VisualSampler::new(sampler_cfg);
            let mut last_processed_frame_id = 0u64;
            let mut last_turn_at: Option<Instant> = None;

            while !aborted.load(Ordering::Relaxed) {
                wake_notify.notified().await;
                if aborted.load(Ordering::Relaxed) {
                    break;
                }
                if frozen_confirm.lock().await.is_some() {
                    continue;
                }

                // 冷却节流：防止游戏自动战斗动画期间高频触发云端 API 限流
                if !min_interval.is_zero() {
                    if let Some(prev_t) = last_turn_at {
                        if prev_t.elapsed() < min_interval {
                            continue;
                        }
                    }
                }

                // 因果门控检查：若有未 ACK 的关键动作在途且未超 600ms 超时，先等待端侧回执防盲目连点
                {
                    let gate = in_flight_gate.lock().await;
                    if let Some((_seq, sent_at)) = *gate {
                        if sent_at.elapsed() < Duration::from_millis(600) {
                            metrics.lock().await.causal_waits_triggered += 1;
                            continue;
                        }
                    }
                }

                let goal_empty = ctx.lock().await.user_goal.is_empty();
                if goal_empty {
                    continue;
                }

                // Drop-Oldest：只取最新帧
                let latest_frame = frame_rx.borrow_and_update().clone();
                let Some(decoded) = latest_frame else {
                    continue;
                };
                let force = force_next_keyframe.swap(false, Ordering::Relaxed);
                if decoded.frame_id == last_processed_frame_id && !force {
                    continue;
                }
                last_processed_frame_id = decoded.frame_id;

                let dual = sampler.process_frame(decoded.frame_id, &decoded.rgb, force);
                {
                    let mut m = metrics.lock().await;
                    m.skipped_static_frames = sampler.skipped_static_frames;
                    m.emitted_keyframes = sampler.emitted_keyframes;
                }
                let Some(dual_frame) = dual else {
                    continue;
                };
                if dual_frame.roi_box.is_some() {
                    metrics.lock().await.roi_crops_emitted += 1;
                }

                // 更新可观测性面板的最新双尺度截图
                {
                    let mut d = dashboard.lock().await;
                    d.latest_global_jpeg_b64 = Some(dual_frame.global_jpeg_b64.clone());
                    d.latest_roi_jpeg_b64 = dual_frame.roi_jpeg_b64.clone();
                    d.latest_roi_box = dual_frame.roi_box;
                }

                let (active_win, _last_applied) = latest_meta.lock().await.clone();
                let turn_input = {
                    let mut c = ctx.lock().await;
                    c.push_hot_frame(dual_frame.clone());
                    let banner = c.interrupted_banner.take();
                    VisionTurnInput {
                        user_goal: c.user_goal.clone(),
                        ledger_summary: c.ledger_summary(),
                        interrupted_banner: banner,
                        active_win: active_win.clone(),
                        latest_frame: dual_frame,
                    }
                };

                let turn_goal = turn_input.user_goal.clone();
                last_turn_at = Some(Instant::now());
                let decision = match provider.decide(turn_input).await {
                    Ok(d) => d,
                    Err(e) => {
                        warn!("VisionProvider error in session {session_id}: {e}");
                        continue;
                    }
                };

                if aborted.load(Ordering::Relaxed) {
                    break;
                }

                let (seq, ledger_lines) = {
                    let mut c = ctx.lock().await;
                    let s = c.record_speculative_action(
                        decision.action.clone(),
                        decision.rationale.clone(),
                    );
                    let lines = c
                        .ledger_summary()
                        .lines()
                        .map(|l| l.to_string())
                        .collect::<Vec<_>>();
                    (s, lines)
                };

                let expected_win_id = if active_win.win_id.is_empty() {
                    None
                } else {
                    Some(active_win.win_id.clone())
                };

                let Some(dc) = dc_holder.lock().await.clone() else {
                    continue;
                };

                // Tier 1 同步安全门控
                match SafetyGate::evaluate_tier1(&turn_goal, &active_win, &decision.action) {
                    SafetyVerdict::Allow => {
                        if !decision.feedback.is_empty() {
                            let _ = send_downlink(
                                &dc,
                                &DownlinkMsg::AssistantFeedback {
                                    text: decision.feedback,
                                    in_flight_seq: seq,
                                },
                            )
                            .await;
                        }
                        if !matches!(decision.action, ActionKind::Noop { .. }) {
                            *in_flight_gate.lock().await = Some((seq, Instant::now()));
                        }
                        // 同步软件光标 / Guide 引导点至实时监控面板
                        let overlay = match &decision.action {
                            ActionKind::Click { point, .. } | ActionKind::DoubleClick { point } => {
                                Some(OverlayPoint {
                                    norm_x: point.x,
                                    norm_y: point.y,
                                    is_guide: false,
                                    label: format!("Click #{seq}"),
                                })
                            }
                            ActionKind::Guide { point, label } => Some(OverlayPoint {
                                norm_x: point.x,
                                norm_y: point.y,
                                is_guide: true,
                                label: label.clone(),
                            }),
                            _ => None,
                        };
                        if overlay.is_some() {
                            dashboard.lock().await.latest_overlay = overlay;
                        }
                        let _ = send_downlink(
                            &dc,
                            &DownlinkMsg::ActionCommand {
                                seq,
                                expected_win_id,
                                kind: decision.action,
                                rationale: decision.rationale,
                            },
                        )
                        .await;
                        metrics.lock().await.actions_dispatched += 1;
                    }
                    SafetyVerdict::EscalateConfirm { risk_reason } => {
                        warn!("Tier 1 intercepted seq={seq}: {risk_reason}");
                        metrics.lock().await.tier1_escalations += 1;
                        let preview = format!("{:?}", decision.action);
                        *frozen_confirm.lock().await = Some(PendingConfirmation {
                            seq,
                            kind: decision.action.clone(),
                            expected_win_id: expected_win_id.clone(),
                            rationale: decision.rationale,
                        });
                        dashboard.lock().await.frozen_confirm_reason = Some(risk_reason.clone());
                        let _ = send_downlink(
                            &dc,
                            &DownlinkMsg::ConfirmRequest {
                                seq,
                                risk_reason,
                                action_preview: preview,
                                pending_kind: decision.action,
                                expected_win_id,
                            },
                        )
                        .await;
                    }
                }

                // 同步仪表盘指标与账本
                {
                    let m_snap = metrics.lock().await.clone();
                    let mut d = dashboard.lock().await;
                    d.metrics = m_snap;
                    d.ledger_lines = ledger_lines;
                }
            }
            info!("Session {session_id} inference loop exited.");
        });
    }

    let offer = RTCSessionDescription::offer(offer_sdp)?;
    pc.set_remote_description(offer).await?;
    let answer = pc.create_answer(None).await?;
    let mut gather_complete = pc.gathering_complete_promise().await;
    pc.set_local_description(answer).await?;
    let _ = gather_complete.recv().await;

    let local_desc = pc
        .local_description()
        .await
        .ok_or_else(|| anyhow::anyhow!("missing local SDP description"))?;
    Ok(local_desc.sdp)
}

async fn send_downlink(dc: &RTCDataChannel, msg: &DownlinkMsg) -> Result<()> {
    let payload = serde_json::to_string(msg)?;
    dc.send_text(payload).await?;
    Ok(())
}
