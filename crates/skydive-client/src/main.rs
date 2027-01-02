use anyhow::{anyhow, Result};
use clap::Parser;
use skydive_client::{
    capture::{detect_macos_screen_index, spawn_macos_screen_capture, SyntheticH264Encoder},
    executor::ExecutorConfig,
    fence::{CoordinateFence, MacOsWindowProbe, SimulatedWindowProbe, WindowProbe},
    macos_perm::{ensure_permissions, focus_or_launch_app},
    override_guard::{detect_logical_screen_size, spawn_mouse_override_guard},
    webrtc_client::SkydiveClient,
};
use skydive_proto::{DownlinkMsg, WindowFingerprint};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{self, AsyncBufReadExt, BufReader};
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(name = "skydive-client", about = "Open-Skydive Desktop Harness (macOS)")]
struct Args {
    #[arg(long, default_value = "http://127.0.0.1:8787")]
    server: String,

    #[arg(long, default_value = "Analyze the screen and click the main action button")]
    goal: String,

    /// 默认安全 dry-run，不真点鼠标键盘；加 --live 才真正执行
    #[arg(long, default_value_t = false)]
    live: bool,

    /// 锁定只允许在标题/应用名包含此字符串的窗口内执行
    #[arg(long)]
    lock_window: Option<String>,

    /// 启动前自动拉起或置前指定应用（如 "The Bazaar"），未设 --lock-window 时自动锁定到该应用
    #[arg(long)]
    focus_app: Option<String>,

    /// 画面源: screen (macOS ffmpeg 真实录屏) | synthetic (内置动态合成测试帧)
    #[arg(long, default_value = "screen")]
    source: String,

    #[arg(long, default_value_t = 4)]
    fps: u32,

    /// 屏幕采集设备索引：`auto` 自动匹配 `Capture screen 0`，或手动填数字（如 `3`）
    #[arg(long, default_value = "auto")]
    screen_index: String,

    /// 采集输出宽度（px），游戏文字场景建议 1280
    #[arg(long, default_value_t = 1280)]
    capture_width: u32,

    #[arg(long, default_value_t = 180)]
    duration_secs: u64,

    /// 开启终端实时交互（随时输入新指令 Barge-in，或输入 y/n 审批 Tier 2 高危操作）
    #[arg(long, default_value_t = false)]
    no_interactive: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let args = Args::parse();

    // 1. 启动前硬校验 macOS 权限，缺权限立即报错退出不挂死
    if args.source == "screen" || args.live {
        ensure_permissions(args.source == "screen", args.live)?;
    }

    // 2. 自动置前或拉起目标应用（例如 "The Bazaar"）
    let mut lock_window = args.lock_window.clone();
    if let Some(app) = &args.focus_app {
        info!("Focusing/launching target app: {app}");
        focus_or_launch_app(app)?;
        if lock_window.is_none() {
            lock_window = Some(app.clone());
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }

    let (screen_w, screen_h) = detect_logical_screen_size();
    let probe: Arc<dyn WindowProbe> = if args.source == "screen" {
        Arc::new(MacOsWindowProbe)
    } else {
        Arc::new(SimulatedWindowProbe::new(WindowFingerprint::new(
            "DemoApp",
            "Skydive Test Window",
        )))
    };

    let fence = CoordinateFence::new(lock_window.clone());
    let exec_cfg = ExecutorConfig {
        live_mode: args.live,
        screen_w,
        screen_h,
    };

    info!(
        "Connecting to {} (live={}, screen={}x{}, lock_window={:?}, source={})",
        args.server, args.live, screen_w, screen_h, lock_window, args.source
    );
    let client = Arc::new(SkydiveClient::connect(&args.server, probe, fence, exec_cfg).await?);

    // 启动物理鼠标抢占监控器（仅在真机屏幕模式启用）
    if args.source == "screen" {
        let last_ai_exec_ms = Arc::new(AtomicU64::new(0));
        spawn_mouse_override_guard(
            client.human_override_active.clone(),
            last_ai_exec_ms,
            25,
            Duration::from_millis(2500),
        );
    }

    client.send_user_intent(args.goal.clone(), false).await?;

    let pending_confirm_seq = Arc::new(AtomicU64::new(0));
    {
        let client_dl = client.clone();
        let pending_seq = pending_confirm_seq.clone();
        tokio::spawn(async move {
            let mut rx = client_dl.downlink_rx.lock().await;
            while let Some(msg) = rx.recv().await {
                if let DownlinkMsg::ConfirmRequest {
                    seq,
                    risk_reason,
                    action_preview,
                    ..
                } = msg
                {
                    pending_seq.store(seq, Ordering::Relaxed);
                    println!(
                        "\n>>> [需要人工确认 seq={seq}] {risk_reason}\n>>> 预览: {action_preview}\n>>> 输入 `y` 放行，输入 `n` 拒绝，或直接输入新指令打断："
                    );
                }
            }
        });
    }

    if !args.no_interactive {
        let client_repl = client.clone();
        let pending_seq = pending_confirm_seq.clone();
        tokio::spawn(async move {
            println!("=== 交互模式已就绪：随时输入新指令(Barge-in) | y/n(审批) | resume | abort ===");
            let mut lines = BufReader::new(io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let cmd = line.trim();
                if cmd.is_empty() {
                    continue;
                }
                match cmd {
                    "y" | "Y" => {
                        let seq = pending_seq.swap(0, Ordering::Relaxed);
                        if seq > 0 {
                            let _ = client_repl.send_confirm_decision(seq, true).await;
                        }
                    }
                    "n" | "N" => {
                        let seq = pending_seq.swap(0, Ordering::Relaxed);
                        if seq > 0 {
                            let _ = client_repl.send_confirm_decision(seq, false).await;
                        }
                    }
                    "resume" => {
                        client_repl
                            .human_override_active
                            .store(false, Ordering::Relaxed);
                        info!("Manually resumed AI control.");
                    }
                    "abort" | "esc" => {
                        let _ = client_repl.abort_session("User typed abort").await;
                        std::process::exit(0);
                    }
                    new_goal => {
                        let _ = client_repl.send_user_intent(new_goal, true).await;
                    }
                }
            }
        });
    }

    let frame_dur = Duration::from_millis((1000 / args.fps.max(1)) as u64);
    if args.source == "screen" {
        let screen_idx = if args.screen_index.eq_ignore_ascii_case("auto") {
            let idx = detect_macos_screen_index()?;
            info!("Auto-detected macOS screen capture index: {idx}");
            idx
        } else {
            args.screen_index
                .parse::<u32>()
                .map_err(|_| anyhow!("invalid --screen-index: {}", args.screen_index))?
        };
        let mut rx = spawn_macos_screen_capture(args.fps, screen_idx, args.capture_width)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(args.duration_secs);
        let mut frame_id = 0u64;
        while tokio::time::Instant::now() < deadline {
            tokio::select! {
                Some(h264) = rx.recv() => {
                    frame_id += 1;
                    client.send_h264_frame(frame_id, h264, frame_dur).await?;
                }
                _ = tokio::signal::ctrl_c() => {
                    client.abort_session("Ctrl+C emergency stop").await?;
                    return Ok(());
                }
            }
        }
    } else {
        let mut enc = SyntheticH264Encoder::new(640, 360)?;
        for i in 1..=20u64 {
            let variant = if i < 10 { 0 } else { 1 };
            let img = enc.make_test_frame(variant);
            let h264 = enc.encode_rgb(&img)?;
            client.send_h264_frame(i, h264, frame_dur).await?;
            tokio::time::sleep(frame_dur).await;
        }
    }

    client.abort_session("Session duration finished").await?;
    Ok(())
}
