pub mod context;
pub mod provider;
pub mod safety;
pub mod sampler;
pub mod webrtc_session;

use anyhow::Result;
use axum::{
    extract::State,
    http::StatusCode,
    response::Html,
    routing::{get, post},
    Json, Router,
};
use provider::VisionProvider;
use sampler::SamplerConfig;
use skydive_proto::{SdpAnswerResponse, SdpOfferRequest};
use std::{net::SocketAddr, sync::Arc};
use tokio::sync::Mutex;
use tracing::info;
use webrtc_session::{handle_webrtc_offer, DashboardSnapshot, SessionMetrics};

#[derive(Clone)]
pub struct AppState {
    pub provider: Arc<dyn VisionProvider>,
    pub sampler_cfg: SamplerConfig,
    pub metrics: Arc<Mutex<SessionMetrics>>,
    pub dashboard: Arc<Mutex<DashboardSnapshot>>,
}

impl AppState {
    pub fn new(provider: Arc<dyn VisionProvider>, sampler_cfg: SamplerConfig) -> Self {
        Self {
            provider,
            sampler_cfg,
            metrics: Arc::new(Mutex::new(SessionMetrics::default())),
            dashboard: Arc::new(Mutex::new(DashboardSnapshot::default())),
        }
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(dashboard_html))
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/state", get(state_handler))
        .route("/webrtc/offer", post(offer_handler))
        .with_state(state)
}

async fn state_handler(State(state): State<AppState>) -> Json<DashboardSnapshot> {
    let m = state.metrics.lock().await.clone();
    let mut snap = state.dashboard.lock().await.clone();
    snap.metrics = m;
    Json(snap)
}

async fn offer_handler(
    State(state): State<AppState>,
    Json(req): Json<SdpOfferRequest>,
) -> Result<Json<SdpAnswerResponse>, (StatusCode, String)> {
    info!("Received WebRTC SDP offer for session={}", req.session_id);
    let answer_sdp = handle_webrtc_offer(
        req.session_id.clone(),
        req.sdp,
        state.provider.clone(),
        state.sampler_cfg.clone(),
        state.metrics.clone(),
        state.dashboard.clone(),
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(SdpAnswerResponse {
        session_id: req.session_id,
        sdp: answer_sdp,
    }))
}

async fn dashboard_html() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <title>Open-Skydive Live Telemetry</title>
  <style>
    body { font-family: -apple-system, BlinkMacSystemFont, sans-serif; margin: 24px; background: #0f172a; color: #e2e8f0; }
    h1 { font-size: 20px; margin: 0 0 12px; }
    .grid { display: grid; grid-template-columns: repeat(4, 1fr); gap: 12px; margin-bottom: 16px; }
    .card { background: #1e293b; border: 1px solid #334155; border-radius: 8px; padding: 12px; }
    .k { font-size: 12px; color: #94a3b8; }
    .v { font-size: 20px; font-weight: 700; margin-top: 4px; color: #38bdf8; }
    .imgs { display: grid; grid-template-columns: 2fr 1fr; gap: 16px; margin-bottom: 16px; }
    .stage { position: relative; }
    .stage canvas { position: absolute; inset: 0; width: 100%; height: 100%; pointer-events: none; }
    img { width: 100%; display: block; border-radius: 6px; border: 1px solid #334155; background: #020617; min-height: 180px; object-fit: contain; }
    pre { background: #020617; padding: 12px; border-radius: 8px; border: 1px solid #334155; overflow-x: auto; font-size: 12px; }
    .alert { background: #7f1d1d; color: #fecaca; padding: 10px 14px; border-radius: 6px; margin-bottom: 12px; display: none; }
  </style>
</head>
<body>
  <h1>Open-Skydive Live Telemetry（每 500ms 刷新）</h1>
  <div id="alert" class="alert"></div>
  <div class="grid">
    <div class="card"><div class="k">Decoded / Skipped Static</div><div id="m1" class="v">-</div></div>
    <div class="card"><div class="k">Keyframes / ROI / Opus RTP</div><div id="m2" class="v">-</div></div>
    <div class="card"><div class="k">Dispatched / ACK / NACK</div><div id="m3" class="v">-</div></div>
    <div class="card"><div class="k">Tier1 Blocks / Rollbacks / VAD</div><div id="m4" class="v">-</div></div>
  </div>
  <div class="imgs">
    <div class="card">
      <div class="k">Global Low-Res Frame + Software Cursor / Guide Overlay</div>
      <div class="stage">
        <img id="img-global" alt="global" />
        <canvas id="overlay-canvas"></canvas>
      </div>
    </div>
    <div class="card"><div class="k">Dirty Rect High-Res ROI</div><img id="img-roi" alt="roi" /></div>
  </div>
  <div class="card">
    <div class="k">Goal & Active Window & Action Ledger</div>
    <pre id="ledger">Waiting for session...</pre>
  </div>
  <script>
    async function poll() {
      try {
        const s = await (await fetch('/api/state')).json();
        const m = s.metrics;
        document.getElementById('m1').textContent = `${m.decoded_frames} / ${m.skipped_static_frames}`;
        document.getElementById('m2').textContent = `${m.emitted_keyframes} / ${m.roi_crops_emitted} / ${m.audio_rtp_packets_received}`;
        document.getElementById('m3').textContent = `${m.actions_dispatched} / ${m.actions_acked} / ${m.actions_nacked}`;
        document.getElementById('m4').textContent = `${m.tier1_escalations} / ${m.rollbacks_executed} / ${m.vad_speech_events}`;
        const imgG = document.getElementById('img-global');
        if (s.latest_global_jpeg_b64) imgG.src = 'data:image/jpeg;base64,' + s.latest_global_jpeg_b64;
        if (s.latest_roi_jpeg_b64) document.getElementById('img-roi').src = 'data:image/jpeg;base64,' + s.latest_roi_jpeg_b64;
        const cvs = document.getElementById('overlay-canvas');
        if (cvs && imgG.clientWidth > 0) {
          cvs.width = imgG.clientWidth;
          cvs.height = imgG.clientHeight;
          const ctx = cvs.getContext('2d');
          ctx.clearRect(0, 0, cvs.width, cvs.height);
          if (s.latest_overlay) {
            const px = (s.latest_overlay.norm_x / 1000) * cvs.width;
            const py = (s.latest_overlay.norm_y / 1000) * cvs.height;
            ctx.beginPath();
            ctx.arc(px, py, s.latest_overlay.is_guide ? 18 : 10, 0, Math.PI * 2);
            ctx.strokeStyle = s.latest_overlay.is_guide ? '#2dd4bf' : '#f43f5e';
            ctx.lineWidth = 3;
            ctx.stroke();
            ctx.fillStyle = s.latest_overlay.is_guide ? '#0f766e' : '#be123c';
            ctx.font = 'bold 12px sans-serif';
            ctx.fillText(s.latest_overlay.label, px + 14, py - 8);
          }
        }
        const alertEl = document.getElementById('alert');
        if (s.frozen_confirm_reason) {
          alertEl.style.display = 'block';
          alertEl.textContent = 'TIER 2 FROZEN: ' + s.frozen_confirm_reason;
        } else {
          alertEl.style.display = 'none';
        }
        document.getElementById('ledger').textContent =
          `Session: ${s.session_id} | Provider: ${s.provider}\nWindow: ${s.active_window}\nGoal: ${s.user_goal}\n\n` +
          (s.ledger_lines || []).join('\n');
      } catch (e) {}
    }
    setInterval(poll, 500);
    poll();
  </script>
</body>
</html>"#,
    )
}

pub async fn serve(addr: SocketAddr, state: AppState) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(
        "skydive-server listening on http://{} (provider={}, dashboard=http://{}/)",
        listener.local_addr()?,
        state.provider.name(),
        listener.local_addr()?
    );
    axum::serve(listener, build_router(state)).await?;
    Ok(())
}
