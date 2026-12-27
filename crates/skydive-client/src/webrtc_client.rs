use crate::{
    executor::{ActionExecutor, ExecutorConfig},
    fence::{CoordinateFence, WindowProbe},
};
use anyhow::Result;
use bytes::Bytes;
use skydive_proto::{DownlinkMsg, SdpAnswerResponse, SdpOfferRequest, UplinkMsg};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, Mutex, Notify};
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
    media::Sample,
    peer_connection::{
        configuration::RTCConfiguration, sdp::session_description::RTCSessionDescription,
        RTCPeerConnection,
    },
    rtp_transceiver::rtp_codec::RTCRtpCodecCapability,
    track::track_local::{
        track_local_static_sample::TrackLocalStaticSample, TrackLocal,
    },
};

pub struct SkydiveClient {
    pub session_id: String,
    pub pc: Arc<RTCPeerConnection>,
    pub video_track: Arc<TrackLocalStaticSample>,
    pub audio_track: Arc<TrackLocalStaticSample>,
    pub dc: Arc<RTCDataChannel>,
    pub last_ack_seq: Arc<AtomicU64>,
    pub human_override_active: Arc<AtomicBool>,
    pub downlink_rx: Mutex<mpsc::UnboundedReceiver<DownlinkMsg>>,
    window_probe: Arc<dyn WindowProbe>,
    screen_w: u32,
    screen_h: u32,
}

impl SkydiveClient {
    pub async fn connect(
        server_url: &str,
        window_probe: Arc<dyn WindowProbe>,
        fence: CoordinateFence,
        exec_cfg: ExecutorConfig,
    ) -> Result<Self> {
        let session_id = uuid::Uuid::new_v4().to_string();

        let mut m = MediaEngine::default();
        m.register_default_codecs()?;
        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut m)?;

        let api = APIBuilder::new()
            .with_media_engine(m)
            .with_interceptor_registry(registry)
            .build();

        let pc = Arc::new(
            api.new_peer_connection(RTCConfiguration {
                ice_servers: vec![RTCIceServer {
                    urls: vec![],
                    ..Default::default()
                }],
                ..Default::default()
            })
            .await?,
        );

        let video_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90000,
                ..Default::default()
            },
            "desktop-video".to_owned(),
            "open-skydive".to_owned(),
        ));

        let _rtp_sender = pc
            .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await?;

        let audio_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48000,
                channels: 2,
                ..Default::default()
            },
            "mic-audio".to_owned(),
            "open-skydive".to_owned(),
        ));
        let _audio_sender = pc
            .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await?;

        let dc = pc.create_data_channel("skydive-ctrl", None).await?;
        let dc_open_notify = Arc::new(Notify::new());
        {
            let notify = dc_open_notify.clone();
            dc.on_open(Box::new(move || {
                info!("Client DataChannel open");
                notify.notify_one();
                Box::pin(async {})
            }));
        }

        let (downlink_tx, downlink_rx) = mpsc::unbounded_channel::<DownlinkMsg>();
        let last_ack_seq = Arc::new(AtomicU64::new(0));
        let human_override_active = Arc::new(AtomicBool::new(false));
        let screen_w = exec_cfg.screen_w;
        let screen_h = exec_cfg.screen_h;
        let live_mode = exec_cfg.live_mode;
        let executor = Arc::new(ActionExecutor::new(exec_cfg));
        let fence = Arc::new(fence);

        {
            let dc_send = dc.clone();
            let window_probe = window_probe.clone();
            let fence = fence.clone();
            let executor = executor.clone();
            let last_ack_seq = last_ack_seq.clone();
            let human_override_active = human_override_active.clone();

            dc.on_message(Box::new(move |msg| {
                let dc_send = dc_send.clone();
                let window_probe = window_probe.clone();
                let fence = fence.clone();
                let executor = executor.clone();
                let last_ack_seq = last_ack_seq.clone();
                let human_override_active = human_override_active.clone();
                let downlink_tx = downlink_tx.clone();

                Box::pin(async move {
                    let Ok(text) = std::str::from_utf8(&msg.data) else {
                        return;
                    };
                    let Ok(dl) = serde_json::from_str::<DownlinkMsg>(text) else {
                        warn!("Invalid downlink JSON: {text}");
                        return;
                    };
                    let _ = downlink_tx.send(dl.clone());

                    match dl {
                        DownlinkMsg::ActionCommand {
                            seq,
                            expected_win_id,
                            kind,
                            rationale,
                        } => {
                            let cur_win = window_probe.current_window();
                            if human_override_active.load(Ordering::Relaxed) {
                                warn!("Human override active, dropping seq={seq}");
                                let _ = send_uplink(
                                    &dc_send,
                                    &UplinkMsg::ActionNack {
                                        seq,
                                        reason: skydive_proto::NackReason::HumanOverride,
                                        actual_win_id: cur_win.win_id,
                                    },
                                )
                                .await;
                                return;
                            }

                            // 坐标栅栏校验（Coordinate-Fencing）
                            if let Err(reason) = fence.verify(expected_win_id.as_deref(), &cur_win) {
                                warn!(
                                    "CoordinateFence blocked seq={seq} ({reason:?}): expected={expected_win_id:?}, actual={}",
                                    cur_win.win_id
                                );
                                let _ = send_uplink(
                                    &dc_send,
                                    &UplinkMsg::ActionNack {
                                        seq,
                                        reason,
                                        actual_win_id: cur_win.win_id,
                                    },
                                )
                                .await;
                                return;
                            }

                            info!("Executing seq={seq} ({rationale}): {:?}", kind);
                            if let Err(e) = executor.execute(&kind) {
                                warn!("Executor failed on seq={seq}: {e}");
                                return;
                            }
                            last_ack_seq.store(seq, Ordering::Relaxed);
                            let _ = send_uplink(
                                &dc_send,
                                &UplinkMsg::ActionAck {
                                    seq,
                                    applied_at_ms: now_ms(),
                                    dry_run: !live_mode,
                                },
                            )
                            .await;
                        }
                        DownlinkMsg::ConfirmRequest {
                            seq,
                            risk_reason,
                            action_preview,
                            ..
                        } => {
                            warn!(
                                "[TIER 2 VISUAL FRICTION] seq={seq} blocked! reason={risk_reason} preview={action_preview}"
                            );
                        }
                        DownlinkMsg::AssistantFeedback { text, in_flight_seq } => {
                            debug!("AssistantFeedback(seq={in_flight_seq}): {text}");
                        }
                        DownlinkMsg::RollbackAck {
                            rolled_back_to_seq,
                            dropped_count,
                        } => {
                            info!(
                                "Server confirmed KV/context rollback to seq={rolled_back_to_seq} (dropped={dropped_count})"
                            );
                        }
                    }
                })
            }));
        }

        // 创建 Offer 并等待 ICE Gathering 完成
        let offer = pc.create_offer(None).await?;
        let mut gather_complete = pc.gathering_complete_promise().await;
        pc.set_local_description(offer).await?;
        let _ = gather_complete.recv().await;
        let local_sdp = pc
            .local_description()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing local offer SDP"))?
            .sdp;

        let http = reqwest::Client::new();
        let url = format!("{}/webrtc/offer", server_url.trim_end_matches('/'));
        let resp: SdpAnswerResponse = http
            .post(&url)
            .json(&SdpOfferRequest {
                session_id: session_id.clone(),
                sdp: local_sdp,
            })
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        pc.set_remote_description(RTCSessionDescription::answer(resp.sdp)?)
            .await?;

        // 等待 DataChannel 真正打开（最多 5s）
        tokio::time::timeout(Duration::from_secs(5), dc_open_notify.notified()).await?;

        Ok(Self {
            session_id,
            pc,
            video_track,
            audio_track,
            dc,
            last_ack_seq,
            human_override_active,
            downlink_rx: Mutex::new(downlink_rx),
            window_probe,
            screen_w,
            screen_h,
        })
    }

    pub async fn send_audio_opus_frame(
        &self,
        opus_payload: Bytes,
        duration: Duration,
        speaking: bool,
        rms_db: f32,
    ) -> Result<()> {
        self.audio_track
            .write_sample(&Sample {
                data: opus_payload,
                duration,
                ..Default::default()
            })
            .await?;
        if speaking {
            send_uplink(
                &self.dc,
                &UplinkMsg::AudioVad {
                    speaking,
                    rms_db,
                    timestamp_ms: now_ms(),
                },
            )
            .await?;
        }
        Ok(())
    }

    pub async fn send_h264_frame(&self, frame_id: u64, annexb: Bytes, duration: Duration) -> Result<()> {
        let active_win = self.window_probe.current_window();
        let meta = UplinkMsg::FrameMeta {
            frame_id,
            captured_at_ms: now_ms(),
            last_applied_action_seq: self.last_ack_seq.load(Ordering::Relaxed),
            active_win,
            screen_w: self.screen_w,
            screen_h: self.screen_h,
        };
        send_uplink(&self.dc, &meta).await?;
        self.video_track
            .write_sample(&Sample {
                data: annexb,
                duration,
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    pub async fn send_user_intent(&self, text: impl Into<String>, barge_in: bool) -> Result<()> {
        let msg = UplinkMsg::UserIntent {
            text: text.into(),
            barge_in,
            last_ack_seq: self.last_ack_seq.load(Ordering::Relaxed),
        };
        send_uplink(&self.dc, &msg).await
    }

    pub async fn send_confirm_decision(&self, seq: u64, approved: bool) -> Result<()> {
        send_uplink(&self.dc, &UplinkMsg::ConfirmDecision { seq, approved }).await
    }

    pub async fn abort_session(&self, reason: impl Into<String>) -> Result<()> {
        self.human_override_active.store(true, Ordering::Relaxed);
        send_uplink(&self.dc, &UplinkMsg::SessionAbort { reason: reason.into() }).await?;
        let _ = self.pc.close().await;
        Ok(())
    }
}

async fn send_uplink(dc: &RTCDataChannel, msg: &UplinkMsg) -> Result<()> {
    let payload = serde_json::to_string(msg)?;
    dc.send_text(payload).await?;
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
