use anyhow::Result;
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use skydive_proto::ActionKind;
use std::time::Duration;
use tracing::info;

#[derive(Debug, Clone)]
pub struct ExecutorConfig {
    pub live_mode: bool,
    pub screen_w: u32,
    pub screen_h: u32,
}

impl Default for ExecutorConfig {
    fn default() -> Self {
        Self {
            live_mode: false,
            screen_w: 1440,
            screen_h: 900,
        }
    }
}

pub struct ActionExecutor {
    cfg: ExecutorConfig,
}

impl ActionExecutor {
    pub fn new(cfg: ExecutorConfig) -> Self {
        Self { cfg }
    }

    pub fn execute(&self, action: &ActionKind) -> Result<()> {
        if !self.cfg.live_mode {
            // 默认 --dry-run 安全仿真：完整映射坐标并记录，绝不触碰真实键鼠
            match action {
                ActionKind::Click { point, right_button } => {
                    let (x, y) = point.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                    info!("[DRY-RUN] Click at logical ({x}, {y}) right={right_button}");
                }
                ActionKind::DoubleClick { point } => {
                    let (x, y) = point.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                    info!("[DRY-RUN] DoubleClick at logical ({x}, {y})");
                }
                ActionKind::Drag { from, to, duration_ms } => {
                    let (x0, y0) = from.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                    let (x1, y1) = to.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                    info!("[DRY-RUN] Macro Drag ({x0},{y0}) -> ({x1},{y1}) in {duration_ms}ms");
                }
                ActionKind::Scroll { point, delta_y } => {
                    let (x, y) = point.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                    info!("[DRY-RUN] Scroll at ({x},{y}) delta_y={delta_y}");
                }
                ActionKind::TypeText { text } => {
                    info!("[DRY-RUN] TypeText: {:?}", text);
                }
                ActionKind::Hotkey { keys } => {
                    info!("[DRY-RUN] Hotkey: {:?}", keys);
                }
                ActionKind::Guide { point, label } => {
                    let (x, y) = point.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                    info!("[GUIDE OVERLAY] Highlight ({x}, {y}) label={label:?}");
                }
                ActionKind::Noop { reason } => {
                    info!("[DRY-RUN] Noop: {reason}");
                }
            }
            return Ok(());
        }

        // --live 真实执行模式（需要 macOS 辅助功能权限）
        let mut enigo = Enigo::new(&Settings::default())?;
        match action {
            ActionKind::Click { point, right_button } => {
                let (x, y) = point.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                enigo.move_mouse(x, y, Coordinate::Abs)?;
                let btn = if *right_button { Button::Right } else { Button::Left };
                enigo.button(btn, Direction::Click)?;
            }
            ActionKind::DoubleClick { point } => {
                let (x, y) = point.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                enigo.move_mouse(x, y, Coordinate::Abs)?;
                enigo.button(Button::Left, Direction::Click)?;
                std::thread::sleep(Duration::from_millis(60));
                enigo.button(Button::Left, Direction::Click)?;
            }
            ActionKind::Drag { from, to, duration_ms } => {
                let (x0, y0) = from.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                let (x1, y1) = to.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                enigo.move_mouse(x0, y0, Coordinate::Abs)?;
                enigo.button(Button::Left, Direction::Press)?;
                // 60Hz 本地宏动作平滑插值，避免云端 2 FPS 过冲
                let steps = ((*duration_ms / 16).max(5)) as i32;
                for i in 1..=steps {
                    let t = i as f32 / steps as f32;
                    let cx = x0 + ((x1 - x0) as f32 * t).round() as i32;
                    let cy = y0 + ((y1 - y0) as f32 * t).round() as i32;
                    enigo.move_mouse(cx, cy, Coordinate::Abs)?;
                    std::thread::sleep(Duration::from_millis(16));
                }
                enigo.button(Button::Left, Direction::Release)?;
            }
            ActionKind::Scroll { point, delta_y } => {
                let (x, y) = point.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                enigo.move_mouse(x, y, Coordinate::Abs)?;
                enigo.scroll(*delta_y, Axis::Vertical)?;
            }
            ActionKind::TypeText { text } => {
                enigo.text(text)?;
            }
            ActionKind::Hotkey { keys } => {
                for k in keys {
                    if let Some(key) = map_key(k) {
                        enigo.key(key, Direction::Click)?;
                    }
                }
            }
            ActionKind::Guide { point, label } => {
                let (x, y) = point.to_screen_coords(self.cfg.screen_w, self.cfg.screen_h);
                info!("[GUIDE OVERLAY] Highlight ({x}, {y}) label={label:?}");
            }
            ActionKind::Noop { .. } => {}
        }
        Ok(())
    }
}

fn map_key(k: &str) -> Option<Key> {
    match k.to_lowercase().as_str() {
        "enter" | "return" => Some(Key::Return),
        "esc" | "escape" => Some(Key::Escape),
        "tab" => Some(Key::Tab),
        "space" => Some(Key::Space),
        "backspace" => Some(Key::Backspace),
        "meta" | "cmd" | "command" => Some(Key::Meta),
        "ctrl" | "control" => Some(Key::Control),
        "shift" => Some(Key::Shift),
        "alt" | "option" => Some(Key::Alt),
        s if s.len() == 1 => s.chars().next().map(Key::Unicode),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_proto::NormPoint;

    #[test]
    fn dry_run_handles_all_action_primitives() {
        let exec = ActionExecutor::new(ExecutorConfig::default());
        let actions = vec![
            ActionKind::Click {
                point: NormPoint::new(500.0, 500.0),
                right_button: false,
            },
            ActionKind::DoubleClick {
                point: NormPoint::new(200.0, 300.0),
            },
            ActionKind::Drag {
                from: NormPoint::new(100.0, 100.0),
                to: NormPoint::new(400.0, 400.0),
                duration_ms: 120,
            },
            ActionKind::Scroll {
                point: NormPoint::new(500.0, 500.0),
                delta_y: -80,
            },
            ActionKind::TypeText {
                text: "hello".into(),
            },
            ActionKind::Hotkey {
                keys: vec!["meta".into(), "c".into()],
            },
            ActionKind::Guide {
                point: NormPoint::new(800.0, 100.0),
                label: "Settings".into(),
            },
            ActionKind::Noop {
                reason: "idle".into(),
            },
        ];
        for a in actions {
            assert!(exec.execute(&a).is_ok());
        }
    }
}
