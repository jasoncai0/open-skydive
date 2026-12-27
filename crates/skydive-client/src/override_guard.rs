use enigo::{Enigo, Mouse, Settings};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tracing::{info, warn};

/// 探测本机主显示器真实逻辑分辨率（自动适配 Retina 2x 缩放，避免坐标映射偏移）
pub fn detect_logical_screen_size() -> (u32, u32) {
    if let Ok(enigo) = Enigo::new(&Settings::default()) {
        if let Ok((w, h)) = enigo.main_display() {
            if w > 0 && h > 0 {
                return (w as u32, h as u32);
            }
        }
    }
    (1440, 900)
}

/// 物理鼠标抢占监控器（Human Override Guard）：
/// 一旦检测到非 AI 导致的物理鼠标大幅移动，立即置位 `human_override_active = true` 锁死本地注入；
/// 人类停手超过 `cooldown` 后自动恢复观察态。
pub fn spawn_mouse_override_guard(
    human_override_active: Arc<AtomicBool>,
    last_ai_exec_ms: Arc<AtomicU64>,
    move_threshold_px: i32,
    cooldown: Duration,
) {
    std::thread::spawn(move || {
        let Ok(enigo) = Enigo::new(&Settings::default()) else {
            return;
        };
        let mut last_pos = enigo.location().unwrap_or((0, 0));
        let mut last_human_move_at: Option<Instant> = None;

        loop {
            std::thread::sleep(Duration::from_millis(80));
            let Ok(curr) = enigo.location() else {
                continue;
            };
            let dx = (curr.0 - last_pos.0).abs();
            let dy = (curr.1 - last_pos.1).abs();
            last_pos = curr;

            let since_ai_ms = now_ms().saturating_sub(last_ai_exec_ms.load(Ordering::Relaxed));
            if (dx + dy) >= move_threshold_px && since_ai_ms > 220 {
                last_human_move_at = Some(Instant::now());
                if !human_override_active.swap(true, Ordering::Relaxed) {
                    warn!(
                        "[HUMAN OVERRIDE] Physical mouse moved ({dx},{dy}px) -> AI injection locked immediately"
                    );
                }
            } else if let Some(t) = last_human_move_at {
                if t.elapsed() >= cooldown && human_override_active.swap(false, Ordering::Relaxed) {
                    info!("[HUMAN OVERRIDE] Mouse idle for {:?} -> Resuming AI control", cooldown);
                    last_human_move_at = None;
                }
            }
        }
    });
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
