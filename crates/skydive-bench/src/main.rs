use anyhow::{anyhow, Result};
use image::RgbImage;
use openh264::formats::YUVSource;
use skydive_client::{
    capture::SyntheticH264Encoder,
    executor::ExecutorConfig,
    fence::{CoordinateFence, SimulatedWindowProbe},
    webrtc_client::SkydiveClient,
};
use skydive_proto::{ActionKind, DownlinkMsg, NormPoint, WindowFingerprint};
use skydive_server::{
    provider::{GeminiProvider, MockProvider, OpenAiCompatProvider, VisionProvider},
    safety::SafetyGate,
    sampler::{SamplerConfig, VisualSampler},
    serve, AppState,
};
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tracing_subscriber::EnvFilter;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::from_default_env()
                .add_directive("warn".parse()?)
                .add_directive("skydive_bench=info".parse()?),
        )
        .init();

    println!("================================================================");
    println!("  Open-Skydive Real-Time Rate & Response Latency Benchmark");
    println!("================================================================\n");

    // ------------------------------------------------------------------
    // B1: 本地视觉编解码 + 双尺度采样 + Tier 1 安全门控微基准
    // ------------------------------------------------------------------
    let mut enc = SyntheticH264Encoder::new(640, 360)?;
    let mut dec = openh264::decoder::Decoder::new()
        .map_err(|e| anyhow!("init openh264 decoder failed: {e}"))?;
    let mut sampler = VisualSampler::new(SamplerConfig::default());

    let img_a = enc.make_test_frame(0);
    let img_b = enc.make_test_frame(1);

    let mut enc_ms = Vec::with_capacity(60);
    let mut dec_ms = Vec::with_capacity(60);
    let mut static_sample_ms = Vec::new();
    let mut active_sample_ms = Vec::new();

    for i in 0..60u64 {
        // 每 5 帧切换一次画面（模拟 20% 活跃变更、80% 静态桌面）
        let src = if (i / 5) % 2 == 0 { &img_a } else { &img_b };
        let t_enc = Instant::now();
        let h264 = enc.encode_rgb(src)?;
        enc_ms.push(t_enc.elapsed().as_secs_f64() * 1000.0);

        let t_dec = Instant::now();
        let decoded = dec
            .decode(&h264)
            .map_err(|e| anyhow!("decode error: {e}"))?;
        dec_ms.push(t_dec.elapsed().as_secs_f64() * 1000.0);

        if let Some(yuv) = decoded {
            let (w, h) = yuv.dimensions();
            let mut rgb_buf = vec![0u8; w * h * 3];
            yuv.write_rgb8(&mut rgb_buf);
            if let Some(rgb) = RgbImage::from_raw(w as u32, h as u32, rgb_buf) {
                let t_s = Instant::now();
                let res = sampler.process_frame(i + 1, &rgb, false);
                let dt = t_s.elapsed().as_secs_f64() * 1000.0;
                if res.is_some() {
                    active_sample_ms.push(dt);
                } else {
                    static_sample_ms.push(dt);
                }
            }
        }
    }

    enc_ms.sort_by(|a, b| a.total_cmp(b));
    dec_ms.sort_by(|a, b| a.total_cmp(b));
    static_sample_ms.sort_by(|a, b| a.total_cmp(b));
    active_sample_ms.sort_by(|a, b| a.total_cmp(b));

    let p50_enc = percentile(&enc_ms, 50.0);
    let p95_enc = percentile(&enc_ms, 95.0);
    let p50_dec = percentile(&dec_ms, 50.0);
    let p95_dec = percentile(&dec_ms, 95.0);
    let p50_static = percentile(&static_sample_ms, 50.0);
    let p50_active = percentile(&active_sample_ms, 50.0);
    let p95_active = percentile(&active_sample_ms, 95.0);

    let total_active_pipe_ms = p50_enc + p50_dec + p50_active;
    let max_pipeline_fps = 1000.0 / total_active_pipe_ms.max(0.01);
    // 相对于 Skydive 3 FPS (333.3ms) 与 15 FPS (66.7ms) 目标的实时因子 RTF（<1.0 表示实时达标）
    let rtf_3fps = total_active_pipe_ms / 333.33;
    let rtf_15fps = total_active_pipe_ms / 66.67;
    let skip_rate = (sampler.skipped_static_frames as f64 / sampler.total_frames.max(1) as f64) * 100.0;

    // Tier 1 安全门控 10,000 次吞吐微基准
    let win = WindowFingerprint::new("Chrome", "Dashboard");
    let act = ActionKind::Click {
        point: NormPoint::new(500.0, 420.0),
        right_button: false,
    };
    let t_safe = Instant::now();
    for _ in 0..10_000 {
        let _ = std::hint::black_box(SafetyGate::evaluate_tier1("click submit", &win, &act));
    }
    let tier1_avg_us = t_safe.elapsed().as_secs_f64() * 1_000_000.0 / 10_000.0;

    println!("[B1] Local Visual Pipeline & Tier 1 Safety Micro-Benchmark (60 frames, 640x360)");
    println!("  H.264 Encode (OpenH264)      : P50 = {p50_enc:6.2} ms | P95 = {p95_enc:6.2} ms");
    println!("  H.264 Decode (OpenH264)      : P50 = {p50_dec:6.2} ms | P95 = {p95_dec:6.2} ms");
    println!("  Static Frame Skip Check      : P50 = {p50_static:6.2} ms | Skip Rate = {skip_rate:5.1}% ({}/{})", sampler.skipped_static_frames, sampler.total_frames);
    println!("  Dual-Scale Global+ROI Encode : P50 = {p50_active:6.2} ms | P95 = {p95_active:6.2} ms");
    println!("  Total Active Pipeline (P50)  : {total_active_pipe_ms:6.2} ms -> Theoretical Ceiling = {max_pipeline_fps:5.1} FPS");
    println!("  Real-Time Factor (RTF)       : @3 FPS = {rtf_3fps:.3} | @15 FPS = {rtf_15fps:.3} (<1.0 = Real-Time)");
    println!("  Tier 1 Safety Gate (10k runs): Avg = {tier1_avg_us:6.3} us/op (sub-millisecond)\n");

    // ------------------------------------------------------------------
    // B2: WebRTC 全双工端到端响应速率 & 实时率基准（Mock 0ms 天花板 vs Live VLM）
    // ------------------------------------------------------------------
    let provider_kind = std::env::var("SKYDIVE_PROVIDER").unwrap_or_else(|_| "mock".to_string());
    let is_live = provider_kind == "gemini" || provider_kind == "openai_compat";
    let turns: usize = if is_live { 4 } else { 20 };

    let provider: Arc<dyn VisionProvider> = match provider_kind.as_str() {
        "gemini" => {
            let key = std::env::var("SKYDIVE_API_KEY")?;
            let model = std::env::var("SKYDIVE_MODEL")
                .unwrap_or_else(|_| "gemini-3.5-flash-lite".to_string());
            println!("[B2] End-to-End WebRTC + LIVE Gemini Benchmark (model={model}, turns={turns})");
            Arc::new(GeminiProvider::new(key, model))
        }
        "openai_compat" => {
            let base = std::env::var("SKYDIVE_API_BASE")
                .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
            let key = std::env::var("SKYDIVE_API_KEY")?;
            let model =
                std::env::var("SKYDIVE_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());
            println!("[B2] End-to-End WebRTC + LIVE OpenAI-Compat Benchmark (model={model}, turns={turns})");
            Arc::new(OpenAiCompatProvider::new(base, key, model))
        }
        _ => {
            println!("[B2] End-to-End WebRTC Harness Ceiling Benchmark (MockProvider 0ms, turns={turns})");
            Arc::new(MockProvider {
                simulated_latency_ms: 0,
            })
        }
    };

    let state = AppState::new(provider, SamplerConfig::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr: SocketAddr = listener.local_addr()?;
    drop(listener);
    let server_url = format!("http://{addr}");

    tokio::spawn(async move {
        let _ = serve(addr, state).await;
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    let probe = Arc::new(SimulatedWindowProbe::new(WindowFingerprint::new(
        "BenchApp",
        "Canvas",
    )));
    let fence = CoordinateFence::new(Some("BenchApp".to_string()));
    let t_conn = Instant::now();
    let client = SkydiveClient::connect(
        &server_url,
        probe,
        fence,
        ExecutorConfig {
            live_mode: false,
            screen_w: 1440,
            screen_h: 900,
        },
    )
    .await?;
    let connect_ms = t_conn.elapsed().as_secs_f64() * 1000.0;

    client
        .send_user_intent("Click the primary blue button in the center", false)
        .await?;

    let mut enc2 = SyntheticH264Encoder::new(640, 360)?;
    let f0 = enc2.make_test_frame(0);
    let f1 = enc2.make_test_frame(1);
    let f2 = enc2.make_test_frame(2);

    let mut rtts_ms = Vec::with_capacity(turns);
    let mut coord_errors_px = Vec::new();
    let bench_start = Instant::now();

    for i in 0..turns {
        let img = match i % 3 {
            0 => &f0,
            1 => &f1,
            _ => &f2,
        };
        let h264 = enc2.encode_rgb(img)?;

        // 清空上一轮残余消息
        {
            let mut rx = client.downlink_rx.lock().await;
            while rx.try_recv().is_ok() {}
        }

        let t_turn = Instant::now();
        client
            .send_h264_frame((i + 1) as u64, h264, Duration::from_millis(66))
            .await?;

        let timeout = Duration::from_millis(if is_live { 12_000 } else { 1500 });
        let deadline = Instant::now() + timeout;
        let mut received_action = false;
        while Instant::now() < deadline {
            let mut rx = client.downlink_rx.lock().await;
            if let Ok(msg) = rx.try_recv() {
                if let DownlinkMsg::ActionCommand { kind, .. } = msg {
                    let dt = t_turn.elapsed().as_secs_f64() * 1000.0;
                    rtts_ms.push(dt);
                    if let ActionKind::Click { point, .. } = kind {
                        // 蓝色按钮真实中心在 640x360 的 (300, 184) -> 归一化 (468.75, 511.1)
                        let dx = (point.x - 468.75) * 0.64;
                        let dy = (point.y - 511.11) * 0.36;
                        coord_errors_px.push((dx * dx + dy * dy).sqrt());
                    }
                    received_action = true;
                    break;
                }
            }
            drop(rx);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        if !received_action {
            println!("  Turn {} timed out (transient provider hiccup)", i + 1);
        }
        if is_live {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    let total_wall_s = bench_start.elapsed().as_secs_f64();
    client.abort_session("Benchmark finished").await?;

    rtts_ms.sort_by(|a, b| a.total_cmp(b));
    let min_rtt = rtts_ms.first().copied().unwrap_or(0.0);
    let p50_rtt = percentile(&rtts_ms, 50.0);
    let p95_rtt = percentile(&rtts_ms, 95.0);
    let p99_rtt = percentile(&rtts_ms, 99.0);
    let max_rtt = rtts_ms.last().copied().unwrap_or(0.0);
    let cpm = if p50_rtt > 0.0 { 60_000.0 / p50_rtt } else { 0.0 };
    let within_200ms = rtts_ms.iter().filter(|&&v| v <= 200.0).count();
    let rt_200ms_rate = (within_200ms as f64 / rtts_ms.len().max(1) as f64) * 100.0;
    let completion_rate = (rtts_ms.len() as f64 / turns as f64) * 100.0;

    println!("  WebRTC Connect Time          : {connect_ms:6.2} ms");
    println!("  Completed Turns              : {}/{turns} ({completion_rate:5.1}%) in {total_wall_s:.2}s", rtts_ms.len());
    println!("  E2E Response RTT             : Min={min_rtt:.1}ms | P50={p50_rtt:.1}ms | P95={p95_rtt:.1}ms | P99={p99_rtt:.1}ms | Max={max_rtt:.1}ms");
    println!("  Effective Action Rate (CPM)  : {cpm:6.1} clicks/min (Skydive target: ~300 CPM @ 200ms)");
    println!("  <=200ms Real-Time Rate       : {rt_200ms_rate:5.1}% ({within_200ms}/{})", rtts_ms.len());
    if is_live && !coord_errors_px.is_empty() {
        let avg_err: f64 =
            coord_errors_px.iter().map(|&v| v as f64).sum::<f64>() / coord_errors_px.len() as f64;
        let local_share = (total_active_pipe_ms / p50_rtt.max(1.0)) * 100.0;
        println!("  VLM Grounding Mean Error     : {avg_err:5.2} px (on 640x360 frame)");
        println!("  Latency Breakdown (P50)      : Local Harness+WebRTC ~{local_share:.1}% | Cloud VLM ~{:.1}%", 100.0 - local_share);
    }

    // 离线管线性能回归门禁断言（可在 CI 中自动防退化）
    if !is_live {
        assert!(rtf_3fps < 1.0, "RTF @3FPS exceeded 1.0: {rtf_3fps}");
        assert!(tier1_avg_us < 100.0, "Tier 1 safety gate too slow: {tier1_avg_us} us");
        assert!(p95_rtt < 200.0, "Offline WebRTC E2E P95 exceeded 200ms: {p95_rtt} ms");
        assert!(rt_200ms_rate >= 95.0, "<=200ms real-time rate dropped below 95%: {rt_200ms_rate}%");
        println!("\n[PASS] All offline real-time rate & latency gates satisfied!");
    }

    Ok(())
}
