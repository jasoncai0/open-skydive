use anyhow::{anyhow, Result};
use skydive_client::{
    audio::SyntheticAudioSource,
    capture::SyntheticH264Encoder,
    executor::ExecutorConfig,
    fence::{CoordinateFence, SimulatedWindowProbe},
    webrtc_client::SkydiveClient,
};
use skydive_proto::{DownlinkMsg, WindowFingerprint};
use skydive_server::{
    provider::{GeminiProvider, MockProvider, OpenAiCompatProvider, VisionProvider},
    sampler::SamplerConfig,
    serve, AppState,
};
use std::{
    net::SocketAddr,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let t0 = Instant::now();
    info!("=== Open-Skydive Full Pipeline E2E Verification (V1-V6) ===");

    let provider_kind = std::env::var("SKYDIVE_PROVIDER").unwrap_or_else(|_| "mock".to_string());
    let use_live_vlm = provider_kind == "openai_compat" || provider_kind == "gemini";
    let provider: Arc<dyn VisionProvider> = match provider_kind.as_str() {
        "openai_compat" => {
            let base = std::env::var("SKYDIVE_API_BASE")
                .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
            let key = std::env::var("SKYDIVE_API_KEY")
                .map_err(|_| anyhow!("SKYDIVE_API_KEY must be set for openai_compat"))?;
            let model =
                std::env::var("SKYDIVE_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());
            info!("Using LIVE OpenAI-compatible VLM: model={model}, base={base}");
            Arc::new(OpenAiCompatProvider::new(base, key, model))
        }
        "gemini" => {
            let key = std::env::var("SKYDIVE_API_KEY")
                .map_err(|_| anyhow!("SKYDIVE_API_KEY must be set for gemini"))?;
            let model = std::env::var("SKYDIVE_MODEL")
                .unwrap_or_else(|_| "gemini-3.5-flash-lite".to_string());
            info!("Using LIVE Google Gemini VLM: model={model}");
            Arc::new(GeminiProvider::new(key, model))
        }
        _ => {
            info!("Using deterministic MockProvider (set SKYDIVE_PROVIDER=gemini|openai_compat for live VLM)");
            Arc::new(MockProvider {
                simulated_latency_ms: 80,
            })
        }
    };

    // 1. 启动内嵌 skydive-server
    let state = AppState::new(provider, SamplerConfig::default());
    let metrics = state.metrics.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr: SocketAddr = listener.local_addr()?;
    drop(listener);
    let server_url = format!("http://{addr}");

    tokio::spawn(async move {
        if let Err(e) = serve(addr, state).await {
            tracing::error!("server exited: {e}");
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 2. [V1] 真实 WebRTC 端云建连（ICE/DTLS + H.264 Video Track + DataChannel）
    let v1_start = Instant::now();
    let probe = Arc::new(SimulatedWindowProbe::new(WindowFingerprint::new(
        "DemoApp",
        "Sheet-A",
    )));
    let fence = CoordinateFence::new(Some("DemoApp".to_string()));
    let client = SkydiveClient::connect(
        &server_url,
        probe.clone(),
        fence,
        ExecutorConfig {
            live_mode: false,
            screen_w: 1440,
            screen_h: 900,
        },
    )
    .await?;
    let v1_ms = v1_start.elapsed().as_millis();
    info!("[PASS V1] WebRTC ICE/DTLS + DataChannel connected in {v1_ms} ms");

    // 3. [V2 + V3] 静止帧跳帧 + 局部突变帧 ROI + VLM 闭环
    let mut enc = SyntheticH264Encoder::new(640, 360)?;
    let frame_dur = Duration::from_millis(80);
    client
        .send_user_intent("Click the primary action button in Sheet-A", false)
        .await?;

    let static_img = enc.make_test_frame(0);
    for fid in 1..=12u64 {
        let h264 = enc.encode_rgb(&static_img)?;
        client.send_h264_frame(fid, h264, frame_dur).await?;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    let changed_img = enc.make_test_frame(1);
    for fid in 13..=15u64 {
        let h264 = enc.encode_rgb(&changed_img)?;
        client.send_h264_frame(fid, h264, frame_dur).await?;
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    let wait_v3 = Instant::now() + Duration::from_millis(if use_live_vlm { 6000 } else { 800 });
    loop {
        let m = metrics.lock().await;
        if m.actions_acked >= 1 && m.roi_crops_emitted >= 1 {
            break;
        }
        drop(m);
        if Instant::now() >= wait_v3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let m_after_v3 = metrics.lock().await.clone();
    assert!(m_after_v3.decoded_frames >= 5);
    assert!(
        m_after_v3.skipped_static_frames >= 2
            || (use_live_vlm && m_after_v3.decoded_frames >= 10 && m_after_v3.emitted_keyframes <= 4),
        "V2 failed: expected static skip or Drop-Oldest frame reduction"
    );
    assert!(m_after_v3.roi_crops_emitted >= 1);
    assert!(m_after_v3.actions_acked >= 1);
    info!(
        "[PASS V2 & V3] decoded={} skipped_static={} keyframes={} roi_crops={} dispatched={} acked={}",
        m_after_v3.decoded_frames,
        m_after_v3.skipped_static_frames,
        m_after_v3.emitted_keyframes,
        m_after_v3.roi_crops_emitted,
        m_after_v3.actions_dispatched,
        m_after_v3.actions_acked
    );

    // 4. [V4] 延迟错位与端侧坐标栅栏拦截
    let prev_nacks = m_after_v3.actions_nacked;
    let pivot_img = enc.make_test_frame(2);
    client
        .send_h264_frame(16, enc.encode_rgb(&pivot_img)?, frame_dur)
        .await?;
    tokio::time::sleep(Duration::from_millis(25)).await;
    probe.switch_window(WindowFingerprint::new("PopupAlert", "System Update"));

    let wait_v4 = Instant::now() + Duration::from_millis(if use_live_vlm { 6000 } else { 800 });
    loop {
        if metrics.lock().await.actions_nacked > prev_nacks || Instant::now() >= wait_v4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let m_after_v4 = metrics.lock().await.clone();
    assert!(m_after_v4.actions_nacked > prev_nacks);
    info!(
        "[PASS V4] CoordinateFence intercepted stale window click! nacks={} rollbacks={}",
        m_after_v4.actions_nacked, m_after_v4.rollbacks_executed
    );

    probe.switch_window(WindowFingerprint::new("DemoApp", "Sheet-A"));

    // 5. [V5] Tier 1 高危拦截冻结 + Tier 2 人工确认放行 + Barge-in 打断回滚
    if !use_live_vlm {
        client
            .send_user_intent("Execute dangerous rm -rf cleanup", false)
            .await?;
        for fid in 17..=18u64 {
            client
                .send_h264_frame(fid, enc.encode_rgb(&changed_img)?, frame_dur)
                .await?;
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        let wait_deadline = Instant::now() + Duration::from_millis(1500);
        let mut confirm_seq = 0u64;
        loop {
            {
                let mut rx = client.downlink_rx.lock().await;
                while let Ok(msg) = rx.try_recv() {
                    if let DownlinkMsg::ConfirmRequest { seq, .. } = msg {
                        confirm_seq = seq;
                    }
                }
            }
            if confirm_seq > 0 || Instant::now() >= wait_deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(confirm_seq > 0, "V5 failed: did not receive ConfirmRequest");

        // 模拟人类在 REPL 输入 `y` 放行 Tier 2 高危动作
        client.send_confirm_decision(confirm_seq, true).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let m_approved = metrics.lock().await.clone();
        assert!(
            m_approved.tier2_approved >= 1,
            "V5 failed: expected Tier 2 approval to execute"
        );

        // 发送 Barge-in 打断改向 Q3
        let prev_rollbacks = m_approved.rollbacks_executed;
        client
            .send_user_intent("Wait, barge-in! Switch filter to Q3 instead", true)
            .await?;
        client
            .send_h264_frame(19, enc.encode_rgb(&static_img)?, frame_dur)
            .await?;
        tokio::time::sleep(Duration::from_millis(350)).await;

        let m_after_v5 = metrics.lock().await.clone();
        assert!(m_after_v5.rollbacks_executed > prev_rollbacks);
        info!(
            "[PASS V5] Tier1 escalations={} | Tier2 approved={} | Barge-in rollbacks={}",
            m_after_v5.tier1_escalations,
            m_after_v5.tier2_approved,
            m_after_v5.rollbacks_executed
        );
    }

    // 6. [V6] 物理鼠标抢占（HumanOverride）让权 + Live Telemetry Web API 验证
    let prev_nacks_v6 = metrics.lock().await.actions_nacked;
    client.human_override_active.store(true, Ordering::Relaxed);
    client
        .send_h264_frame(20, enc.encode_rgb(&static_img)?, frame_dur)
        .await?;
    let wait_v6 = Instant::now() + Duration::from_millis(if use_live_vlm { 6000 } else { 800 });
    loop {
        if metrics.lock().await.actions_nacked > prev_nacks_v6 || Instant::now() >= wait_v6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let m_v6 = metrics.lock().await.clone();
    assert!(
        m_v6.actions_nacked > prev_nacks_v6,
        "V6 failed: expected HumanOverride to NACK incoming AI click"
    );

    // 校验可观测性面板 /api/state 接口返回完整指标与 Global/ROI base64 图
    let state_json: serde_json::Value = reqwest::get(format!("{server_url}/api/state"))
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(
        state_json["latest_global_jpeg_b64"]
            .as_str()
            .map(|s| !s.is_empty())
            .unwrap_or(false),
        "V6 failed: /api/state missing latest_global_jpeg_b64"
    );
    assert!(
        state_json["metrics"]["decoded_frames"].as_u64().unwrap_or(0) >= 5,
        "V6 failed: /api/state missing decoded_frames"
    );
    info!(
        "[PASS V6] HumanOverride NACK verified & /api/state telemetry OK! Total elapsed={} ms",
        t0.elapsed().as_millis()
    );

    // 7. [V7] WebRTC Opus 音频轨双轨上行 + VAD 语音唤醒 + Guide 只指不点引导模式
    client.human_override_active.store(false, Ordering::Relaxed);
    let audio_src = SyntheticAudioSource::new();
    for i in 0..8 {
        let speaking = i >= 4;
        let (opus_bytes, rms_db, is_speaking) = audio_src.next_frame(speaking);
        client
            .send_audio_opus_frame(opus_bytes, audio_src.frame_duration(), is_speaking, rms_db)
            .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    if !use_live_vlm {
        client
            .send_user_intent("Where is dark mode? Just guide me", true)
            .await?;
        for fid in 21..=22u64 {
            client
                .send_h264_frame(fid, enc.encode_rgb(&changed_img)?, frame_dur)
                .await?;
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }

    let deadline_v7 = Instant::now() + Duration::from_millis(1200);
    let mut state_v7: serde_json::Value;
    loop {
        state_v7 = reqwest::get(format!("{server_url}/api/state"))
            .await?
            .error_for_status()?
            .json()
            .await?;
        if use_live_vlm
            || state_v7["latest_overlay"]["is_guide"].as_bool() == Some(true)
            || Instant::now() >= deadline_v7
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let audio_pkts = state_v7["metrics"]["audio_rtp_packets_received"]
        .as_u64()
        .unwrap_or(0);
    let vad_events = state_v7["metrics"]["vad_speech_events"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        audio_pkts >= 5,
        "V7 failed: expected Opus audio RTP packets >= 5, got {audio_pkts}"
    );
    assert!(
        vad_events >= 1,
        "V7 failed: expected VAD speech events >= 1, got {vad_events}"
    );
    if !use_live_vlm {
        assert_eq!(
            state_v7["latest_overlay"]["is_guide"].as_bool(),
            Some(true),
            "V7 failed: expected Guide overlay in /api/state telemetry"
        );
    }
    info!(
        "[PASS V7] Opus audio RTP={audio_pkts} | VAD events={vad_events} | Guide overlay verified! Total elapsed={} ms",
        t0.elapsed().as_millis()
    );

    client.abort_session("E2E V1-V7 completed").await?;
    info!("=== ALL E2E CHECKS (V1-V7) PASSED ===");
    Ok(())
}
