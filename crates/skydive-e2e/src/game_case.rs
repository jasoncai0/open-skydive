use anyhow::Result;
use async_trait::async_trait;
use image::{Rgb, RgbImage};
use skydive_client::{
    capture::SyntheticH264Encoder,
    executor::ExecutorConfig,
    fence::{CoordinateFence, SimulatedWindowProbe},
    webrtc_client::SkydiveClient,
};
use skydive_proto::{ActionKind, DownlinkMsg, NormPoint, WindowFingerprint};
use skydive_server::{
    provider::{GeminiProvider, OpenAiCompatProvider, VisionDecision, VisionProvider, VisionTurnInput},
    sampler::SamplerConfig,
    serve, AppState,
};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::info;
use tracing_subscriber::EnvFilter;

const GAME_W: u32 = 640;
const GAME_H: u32 = 360;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetColor {
    Green,
    Gold,
}

/// 交互式长任务小游戏引擎：Neon Target Arena
/// - 每回合在画布刷新一个目标靶心（绿色普通靶 / 金色高分靶）和一个红色炸弹陷阱
/// - 接收 WebRTC 端侧回传的真实点击落点，判定命中加分 / 误触炸弹扣分 / 通关结算
#[derive(Debug, Clone)]
struct TargetArenaGame {
    round: u32,
    max_rounds: u32,
    score: i32,
    hits: u32,
    misses: u32,
    bomb_hits: u32,
    combo: u32,
    max_combo: u32,
    target_cx: u32,
    target_cy: u32,
    target_radius: u32,
    target_color: TargetColor,
    bomb_cx: u32,
    bomb_cy: u32,
    bomb_radius: u32,
    last_click: Option<(u32, u32, bool)>,
    finished: bool,
}

impl TargetArenaGame {
    fn new(max_rounds: u32) -> Self {
        let mut g = Self {
            round: 1,
            max_rounds,
            score: 0,
            hits: 0,
            misses: 0,
            bomb_hits: 0,
            combo: 0,
            max_combo: 0,
            target_cx: 200,
            target_cy: 180,
            target_radius: 34,
            target_color: TargetColor::Green,
            bomb_cx: 480,
            bomb_cy: 220,
            bomb_radius: 28,
            last_click: None,
            finished: false,
        };
        g.spawn_for_round(1);
        g
    }

    fn spawn_for_round(&mut self, round: u32) {
        // 确定性伪随机分布（保证多回合位置大范围跳动，避开顶栏 HUD 和彼此重叠）
        let positions: &[(u32, u32)] = &[
            (160, 140),
            (470, 150),
            (310, 260),
            (150, 270),
            (510, 250),
            (260, 130),
            (420, 220),
            (200, 210),
            (530, 140),
            (350, 160),
        ];
        let idx = ((round.saturating_sub(1)) as usize) % positions.len();
        let bomb_idx = (idx + 4) % positions.len();
        let (tx, ty) = positions[idx];
        let (bx, by) = positions[bomb_idx];
        self.target_cx = tx;
        self.target_cy = ty;
        self.bomb_cx = bx;
        self.bomb_cy = by;
        // 第 5 回合后出现金色高分靶，配合中途 Barge-in 策略切换
        self.target_color = if round >= 5 && round % 2 == 1 {
            TargetColor::Gold
        } else {
            TargetColor::Green
        };
    }

    fn apply_click(&mut self, norm_pt: &NormPoint) -> bool {
        if self.finished {
            return false;
        }
        let cx = ((norm_pt.x / 1000.0) * GAME_W as f32).round() as i32;
        let cy = ((norm_pt.y / 1000.0) * GAME_H as f32).round() as i32;

        let dt2 = (cx - self.target_cx as i32).pow(2) + (cy - self.target_cy as i32).pow(2);
        let db2 = (cx - self.bomb_cx as i32).pow(2) + (cy - self.bomb_cy as i32).pow(2);
        let hit_target = dt2 <= ((self.target_radius as i32) + 8).pow(2);
        let hit_bomb = db2 <= (self.bomb_radius as i32).pow(2);

        if hit_target {
            self.hits += 1;
            self.combo += 1;
            self.max_combo = self.max_combo.max(self.combo);
            let pts = match self.target_color {
                TargetColor::Green => 10,
                TargetColor::Gold => 25,
            };
            self.score += pts;
            self.last_click = Some((cx.max(0) as u32, cy.max(0) as u32, true));
        } else if hit_bomb {
            self.bomb_hits += 1;
            self.combo = 0;
            self.score -= 15;
            self.last_click = Some((cx.max(0) as u32, cy.max(0) as u32, false));
        } else {
            self.misses += 1;
            self.combo = 0;
            self.last_click = Some((cx.max(0) as u32, cy.max(0) as u32, false));
        }

        if self.round >= self.max_rounds {
            self.finished = true;
        } else {
            self.round += 1;
            self.spawn_for_round(self.round);
        }
        hit_target
    }

    fn render_frame(&self) -> RgbImage {
        let mut img = RgbImage::new(GAME_W, GAME_H);
        // 深色竞技场底色 + 顶栏 HUD
        for y in 0..GAME_H {
            for x in 0..GAME_W {
                let c = if y < 44 {
                    [15, 23, 42]
                } else if (x % 40 == 0) || (y % 40 == 0) {
                    [26, 36, 56]
                } else {
                    [20, 29, 47]
                };
                img.put_pixel(x, y, Rgb(c));
            }
        }

        // 顶栏进度条（绿色填充代表当前回合进度）
        let prog_w = ((self.round as f32 / self.max_rounds.max(1) as f32) * 320.0) as u32;
        fill_rect(&mut img, 20, 14, 320, 16, [51, 65, 85]);
        fill_rect(&mut img, 20, 14, prog_w.min(320), 16, [34, 197, 94]);

        // 顶栏右侧分数条（每个命中画一个青色方块）
        for i in 0..self.hits.min(18) {
            fill_rect(&mut img, 360 + i * 14, 14, 10, 16, [56, 189, 248]);
        }

        if self.finished {
            // 通关胜利横幅（大块亮绿卡片）
            fill_rect(&mut img, 140, 120, 360, 120, [22, 163, 74]);
            fill_rect(&mut img, 160, 140, 320, 80, [240, 253, 244]);
            return img;
        }

        // 绘制红色炸弹陷阱（带内部 X 警告色）
        draw_circle(&mut img, self.bomb_cx, self.bomb_cy, self.bomb_radius, [220, 38, 38]);
        draw_circle(&mut img, self.bomb_cx, self.bomb_cy, self.bomb_radius / 2, [127, 29, 29]);

        // 绘制目标靶心（外环 + 白环 + 亮心）
        let (outer, inner) = match self.target_color {
            TargetColor::Green => ([34, 197, 94], [187, 247, 208]),
            TargetColor::Gold => ([245, 158, 11], [254, 243, 199]),
        };
        draw_circle(&mut img, self.target_cx, self.target_cy, self.target_radius, outer);
        draw_circle(&mut img, self.target_cx, self.target_cy, (self.target_radius * 2) / 3, [255, 255, 255]);
        draw_circle(&mut img, self.target_cx, self.target_cy, self.target_radius / 3, inner);

        // 绘制上一轮点击落点反馈标记
        if let Some((lx, ly, ok)) = self.last_click {
            let col = if ok { [56, 189, 248] } else { [244, 63, 94] };
            draw_circle(&mut img, lx, ly, 7, col);
        }
        img
    }
}

/// 离线像素视觉求解 Provider（真正解码 JPEG 帧找绿色/金色靶心质心，不作弊读取游戏状态）
struct VisionCentroidBotProvider;

#[async_trait]
impl VisionProvider for VisionCentroidBotProvider {
    fn name(&self) -> &'static str {
        "vision_centroid_bot"
    }

    async fn decide(&self, input: VisionTurnInput) -> Result<VisionDecision> {
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        let bytes = B64.decode(&input.latest_frame.global_jpeg_b64)?;
        let img = image::load_from_memory(&bytes)?.to_rgb8();
        let (w, h) = img.dimensions();

        // 在游戏画布区（跳过顶栏 y < 13%）扫描绿色或金色靶心像素质心，主动避开红色炸弹
        let mut sum_x = 0u64;
        let mut sum_y = 0u64;
        let mut cnt = 0u64;
        let start_y = (h as f32 * 0.14) as u32;
        for y in start_y..h {
            for x in 0..w {
                let [r, g, b] = img.get_pixel(x, y).0;
                let is_green = g > 150 && g > r + 40 && g > b + 30;
                let is_gold = r > 200 && g > 130 && b < 90;
                if is_green || is_gold {
                    sum_x += x as u64;
                    sum_y += y as u64;
                    cnt += 1;
                }
            }
        }

        if cnt < 10 {
            return Ok(VisionDecision {
                action: ActionKind::Noop {
                    reason: "No target visible (possibly victory screen)".into(),
                },
                rationale: "No active target detected in frame".into(),
                feedback: "Game round complete".into(),
            });
        }

        let norm_x = (sum_x as f32 / cnt as f32) / w as f32 * 1000.0;
        let norm_y = (sum_y as f32 / cnt as f32) / h as f32 * 1000.0;
        Ok(VisionDecision {
            action: ActionKind::Click {
                point: NormPoint::new(norm_x, norm_y),
                right_button: false,
            },
            rationale: format!(
                "Detected target centroid from decoded JPEG ({norm_x:.1}, {norm_y:.1})"
            ),
            feedback: "Clicking neon target".into(),
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::from_default_env()
                .add_directive("warn".parse()?)
                .add_directive("skydive_game_case=info".parse()?),
        )
        .init();

    let provider_kind = std::env::var("SKYDIVE_PROVIDER").unwrap_or_else(|_| "vision_bot".into());
    let is_live = provider_kind == "gemini" || provider_kind == "openai_compat";
    let max_rounds: u32 = std::env::var("SKYDIVE_GAME_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(if is_live { 5 } else { 20 });
    let save_frames_dir: Option<PathBuf> = std::env::var("SKYDIVE_GAME_FRAMES_DIR")
        .ok()
        .map(PathBuf::from);
    if let Some(dir) = &save_frames_dir {
        std::fs::create_dir_all(dir)?;
    }

    let provider: Arc<dyn VisionProvider> = match provider_kind.as_str() {
        "gemini" => {
            let key = std::env::var("SKYDIVE_API_KEY")?;
            let model = std::env::var("SKYDIVE_MODEL")
                .unwrap_or_else(|_| "gemini-3.5-flash-lite".into());
            info!("=== Long-Horizon Game Case: LIVE Gemini ({model}, {max_rounds} rounds) ===");
            Arc::new(GeminiProvider::new(key, model))
        }
        "openai_compat" => {
            let base = std::env::var("SKYDIVE_API_BASE")
                .unwrap_or_else(|_| "https://api.openai.com/v1".into());
            let key = std::env::var("SKYDIVE_API_KEY")?;
            let model = std::env::var("SKYDIVE_MODEL").unwrap_or_else(|_| "gpt-4o-mini".into());
            info!("=== Long-Horizon Game Case: LIVE OpenAI-Compat ({model}, {max_rounds} rounds) ===");
            Arc::new(OpenAiCompatProvider::new(base, key, model))
        }
        _ => {
            info!("=== Long-Horizon Game Case: Offline Vision-Centroid Bot ({max_rounds} rounds) ===");
            Arc::new(VisionCentroidBotProvider)
        }
    };

    let state = AppState::new(provider, SamplerConfig::default());
    let metrics = state.metrics.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr: SocketAddr = listener.local_addr()?;
    drop(listener);
    let server_url = format!("http://{addr}");

    tokio::spawn(async move {
        let _ = serve(addr, state).await;
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    let probe = Arc::new(SimulatedWindowProbe::new(WindowFingerprint::new(
        "NeonArena",
        "Play Session",
    )));
    let fence = CoordinateFence::new(Some("NeonArena".into()));
    let client = SkydiveClient::connect(
        &server_url,
        probe.clone(),
        fence,
        ExecutorConfig {
            live_mode: false,
            screen_w: GAME_W,
            screen_h: GAME_H,
        },
    )
    .await?;

    client
        .send_user_intent(
            "Play Neon Target Arena: click the bright GREEN or GOLD circular bullseye target. NEVER click the RED bomb circle.",
            false,
        )
        .await?;

    let game = Arc::new(Mutex::new(TargetArenaGame::new(max_rounds)));
    let mut enc = SyntheticH264Encoder::new(GAME_W as usize, GAME_H as usize)?;
    let t_start = Instant::now();
    let mut round_rtts = Vec::new();
    let mut frame_seq = 0u64;
    let mut popup_tested = false;
    let mut barge_in_tested = false;

    loop {
        let (finished, cur_round, frame_rgb) = {
            let g = game.lock().unwrap();
            (g.finished, g.round, g.render_frame())
        };
        if let Some(dir) = &save_frames_dir {
            let _ = frame_rgb.save(dir.join(format!("game_{frame_seq:03}.png")));
        }
        if finished {
            break;
        }

        // 在第 6 回合（或长局中间）注入一次突发系统弹窗，验证长任务中途坐标栅栏防误点
        if !is_live && !popup_tested && cur_round == 6 {
            popup_tested = true;
            frame_seq += 1;
            let h264 = enc.encode_rgb(&frame_rgb)?;
            client
                .send_h264_frame(frame_seq, h264, Duration::from_millis(66))
                .await?;
            tokio::time::sleep(Duration::from_millis(2)).await;
            probe.switch_window(WindowFingerprint::new("OSPopup", "Notification"));
            tokio::time::sleep(Duration::from_millis(120)).await;
            probe.switch_window(WindowFingerprint::new("NeonArena", "Play Session"));
        }

        // 在第 5 回合触发一次 Barge-in 策略指令切换（告知模型金色高分靶出现）
        if !barge_in_tested && cur_round == 5.min(max_rounds) {
            barge_in_tested = true;
            client
                .send_user_intent(
                    "Barge-in: Gold bonus targets are active now! Click the bright GOLD or GREEN bullseye target, avoid RED bomb.",
                    true,
                )
                .await?;
        }

        // 清空队列中旧消息
        {
            let mut rx = client.downlink_rx.lock().await;
            while rx.try_recv().is_ok() {}
        }

        frame_seq += 1;
        let h264 = enc.encode_rgb(&frame_rgb)?;
        let t_round = Instant::now();
        client
            .send_h264_frame(frame_seq, h264, Duration::from_millis(66))
            .await?;

        let timeout = Duration::from_millis(if is_live { 12_000 } else { 1500 });
        let deadline = Instant::now() + timeout;
        let mut acted = false;
        while Instant::now() < deadline {
            let mut rx = client.downlink_rx.lock().await;
            if let Ok(msg) = rx.try_recv() {
                if let DownlinkMsg::ActionCommand { kind, .. } = msg {
                    if let ActionKind::Click { point, .. } = kind {
                        let dt = t_round.elapsed().as_secs_f64() * 1000.0;
                        round_rtts.push(dt);
                        let hit = game.lock().unwrap().apply_click(&point);
                        let g = game.lock().unwrap();
                        info!(
                            "Round {}/{}: click=({:.1},{:.1}) -> {} | score={} combo={} rtt={:.1}ms",
                            cur_round,
                            max_rounds,
                            point.x,
                            point.y,
                            if hit { "HIT!" } else { "MISS" },
                            g.score,
                            g.combo,
                            dt
                        );
                        acted = true;
                        break;
                    }
                }
            }
            drop(rx);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        if !acted {
            // 避免极端偶发超时死循环
            let mut g = game.lock().unwrap();
            g.misses += 1;
            if g.round >= g.max_rounds {
                g.finished = true;
            } else {
                let next_r = g.round + 1;
                g.round = next_r;
                g.spawn_for_round(next_r);
            }
        }
        if is_live {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    // 渲染并保存最终通关胜利帧
    let final_state = game.lock().unwrap().clone();
    if let Some(dir) = &save_frames_dir {
        frame_seq += 1;
        let _ = final_state
            .render_frame()
            .save(dir.join(format!("game_{frame_seq:03}.png")));
    }

    let m = metrics.lock().await.clone();
    client.abort_session("Game session finished").await?;

    round_rtts.sort_by(|a, b| a.total_cmp(b));
    let p50 = if round_rtts.is_empty() {
        0.0
    } else {
        round_rtts[round_rtts.len() / 2]
    };
    let hit_rate = (final_state.hits as f64 / max_rounds.max(1) as f64) * 100.0;

    println!("\n================ NEON TARGET ARENA SUMMARY ================");
    println!("  Provider       : {provider_kind}");
    println!("  Rounds Played  : {max_rounds} (elapsed {:.2}s)", t_start.elapsed().as_secs_f64());
    println!("  Score / Combo  : {} pts | Max Combo = {}", final_state.score, final_state.max_combo);
    println!("  Accuracy       : Hits={}/{max_rounds} ({hit_rate:.1}%) | Misses={} | BombHits={}", final_state.hits, final_state.misses, final_state.bomb_hits);
    println!("  Round RTT P50  : {p50:.1} ms");
    println!("  WebRTC Metrics : decoded={} keyframes={} roi={} acked={} nacked={} rollbacks={}", m.decoded_frames, m.emitted_keyframes, m.roi_crops_emitted, m.actions_acked, m.actions_nacked, m.rollbacks_executed);
    println!("===========================================================\n");

    if !is_live {
        assert_eq!(final_state.bomb_hits, 0, "Bot hit red bomb!");
        assert!(hit_rate >= 90.0, "Offline game hit rate too low: {hit_rate:.1}%");
        assert!(m.roi_crops_emitted >= 10, "Expected continuous ROI tracking across rounds");
    } else {
        assert!(final_state.hits >= 2, "Live VLM should hit at least 2 targets in game");
    }

    Ok(())
}

fn fill_rect(img: &mut RgbImage, x0: u32, y0: u32, w: u32, h: u32, color: [u8; 3]) {
    let max_x = (x0 + w).min(img.width());
    let max_y = (y0 + h).min(img.height());
    for y in y0..max_y {
        for x in x0..max_x {
            img.put_pixel(x, y, Rgb(color));
        }
    }
}

fn draw_circle(img: &mut RgbImage, cx: u32, cy: u32, radius: u32, color: [u8; 3]) {
    let r2 = (radius as i32) * (radius as i32);
    let x0 = cx.saturating_sub(radius);
    let y0 = cy.saturating_sub(radius);
    let x1 = (cx + radius).min(img.width().saturating_sub(1));
    let y1 = (cy + radius).min(img.height().saturating_sub(1));
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = x as i32 - cx as i32;
            let dy = y as i32 - cy as i32;
            if dx * dx + dy * dy <= r2 {
                img.put_pixel(x, y, Rgb(color));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_scores_hits_penalizes_bombs_and_finishes() {
        let mut g = TargetArenaGame::new(3);
        let nx = g.target_cx as f32 / GAME_W as f32 * 1000.0;
        let ny = g.target_cy as f32 / GAME_H as f32 * 1000.0;
        assert!(g.apply_click(&NormPoint::new(nx, ny)));
        assert_eq!(g.hits, 1);
        assert_eq!(g.score, 10);

        let bx = g.bomb_cx as f32 / GAME_W as f32 * 1000.0;
        let by = g.bomb_cy as f32 / GAME_H as f32 * 1000.0;
        assert!(!g.apply_click(&NormPoint::new(bx, by)));
        assert_eq!(g.bomb_hits, 1);
        assert_eq!(g.combo, 0);

        let nx3 = g.target_cx as f32 / GAME_W as f32 * 1000.0;
        let ny3 = g.target_cy as f32 / GAME_H as f32 * 1000.0;
        assert!(g.apply_click(&NormPoint::new(nx3, ny3)));
        assert!(g.finished);
    }
}
