use serde::{Deserialize, Serialize};

/// 归一化坐标系范围：[0, 1000] x [0, 1000]，屏蔽多屏与 DPI 差异
pub const NORM_MAX: f32 = 1000.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NormPoint {
    pub x: f32,
    pub y: f32,
}

impl NormPoint {
    pub fn new(x: f32, y: f32) -> Self {
        Self {
            x: x.clamp(0.0, NORM_MAX),
            y: y.clamp(0.0, NORM_MAX),
        }
    }

    /// 映射归一化坐标到屏幕逻辑像素坐标
    pub fn to_screen_coords(&self, screen_w: u32, screen_h: u32) -> (i32, i32) {
        let sx = ((self.x / NORM_MAX) * screen_w as f32).round() as i32;
        let sy = ((self.y / NORM_MAX) * screen_h as f32).round() as i32;
        (sx, sy)
    }
}

/// 窗口语义指纹，用于端侧坐标栅栏（Coordinate-Fencing）防陈旧点击
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct WindowFingerprint {
    pub app_name: String,
    pub window_title: String,
    /// 逻辑唯一标识（app_name::window_title 或 OS 窗口 ID）
    pub win_id: String,
    pub bounds_x: i32,
    pub bounds_y: i32,
    pub bounds_w: u32,
    pub bounds_h: u32,
}

impl WindowFingerprint {
    pub fn new(app_name: impl Into<String>, window_title: impl Into<String>) -> Self {
        let app = app_name.into();
        let title = window_title.into();
        let win_id = format!("{app}::{title}");
        Self {
            app_name: app,
            window_title: title,
            win_id,
            bounds_x: 0,
            bounds_y: 0,
            bounds_w: 1920,
            bounds_h: 1080,
        }
    }
}

/// OS 无关的抽象动作原语（由端侧 Harness 翻译为 CGEvent / SendInput）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionKind {
    Click {
        point: NormPoint,
        #[serde(default)]
        right_button: bool,
    },
    DoubleClick {
        point: NormPoint,
    },
    Drag {
        from: NormPoint,
        to: NormPoint,
        /// 端侧本地 60-120Hz 平滑插值时长
        duration_ms: u32,
    },
    Scroll {
        point: NormPoint,
        delta_y: i32,
    },
    TypeText {
        text: String,
    },
    Hotkey {
        keys: Vec<String>,
    },
    /// 只指不点的视觉引导模式（Guide Overlay）
    Guide {
        point: NormPoint,
        label: String,
    },
    /// 无需动作，继续观察
    Noop {
        reason: String,
    },
}

/// 云端 → 端侧的 DataChannel 控制消息
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum DownlinkMsg {
    ActionCommand {
        seq: u64,
        /// 决策时看到的预期前台窗口 ID，用于端侧坐标栅栏校验
        expected_win_id: Option<String>,
        kind: ActionKind,
        rationale: String,
    },
    /// Tier 2 高危操作人工确认浮层（Visual Friction）
    ConfirmRequest {
        seq: u64,
        risk_reason: String,
        action_preview: String,
        pending_kind: ActionKind,
        expected_win_id: Option<String>,
    },
    /// 云端实时状态与语音/文本反馈
    AssistantFeedback {
        text: String,
        in_flight_seq: u64,
    },
    /// 确认已回滚 KV / 上下文到指定已 ACK 序号
    RollbackAck {
        rolled_back_to_seq: u64,
        dropped_count: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NackReason {
    StaleWindow,
    WindowLockMismatch,
    OutOfBounds,
    HumanOverride,
    DryRunBlocked,
}

/// 端侧 → 云端的 DataChannel 控制消息
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum UplinkMsg {
    /// 用户新任务意图或中途语音/文本打断（Barge-in）
    UserIntent {
        text: String,
        #[serde(default)]
        barge_in: bool,
        last_ack_seq: u64,
    },
    /// 伴随视频帧的状态锚点（用于因果序列号对齐）
    FrameMeta {
        frame_id: u64,
        captured_at_ms: u64,
        last_applied_action_seq: u64,
        active_win: WindowFingerprint,
        screen_w: u32,
        screen_h: u32,
    },
    ActionAck {
        seq: u64,
        applied_at_ms: u64,
        dry_run: bool,
    },
    ActionNack {
        seq: u64,
        reason: NackReason,
        actual_win_id: String,
    },
    /// 人类对 Tier 2 高危确认弹窗的答复
    ConfirmDecision {
        seq: u64,
        approved: bool,
    },
    /// 麦克风 VAD 语音活跃事件（触发云端因果关键帧采样与语音 Barge-in 预警）
    AudioVad {
        speaking: bool,
        rms_db: f32,
        timestamp_ms: u64,
    },
    /// 双击 Esc 等物理急停
    SessionAbort {
        reason: String,
    },
}

/// HTTP SDP 信令交换载荷
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdpOfferRequest {
    pub session_id: String,
    pub sdp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdpAnswerResponse {
    pub session_id: String,
    pub sdp: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_point_clamps_and_maps_accurately() {
        let p = NormPoint::new(-50.0, 1200.0);
        assert_eq!(p.x, 0.0);
        assert_eq!(p.y, 1000.0);

        let mid = NormPoint::new(500.0, 250.0);
        assert_eq!(mid.to_screen_coords(1920, 1080), (960, 270));
        assert_eq!(mid.to_screen_coords(1512, 982), (756, 246));
    }

    #[test]
    fn downlink_and_uplink_json_roundtrip() {
        let cmd = DownlinkMsg::ActionCommand {
            seq: 7,
            expected_win_id: Some("Chrome::Docs".into()),
            kind: ActionKind::Drag {
                from: NormPoint::new(100.0, 200.0),
                to: NormPoint::new(800.0, 600.0),
                duration_ms: 240,
            },
            rationale: "drag slider".into(),
        };
        let s = serde_json::to_string(&cmd).unwrap();
        let back: DownlinkMsg = serde_json::from_str(&s).unwrap();
        match back {
            DownlinkMsg::ActionCommand { seq, kind, .. } => {
                assert_eq!(seq, 7);
                assert!(matches!(kind, ActionKind::Drag { duration_ms: 240, .. }));
            }
            _ => panic!("unexpected variant"),
        }

        let vad = UplinkMsg::AudioVad {
            speaking: true,
            rms_db: -19.2,
            timestamp_ms: 123456,
        };
        let s2 = serde_json::to_string(&vad).unwrap();
        let back2: UplinkMsg = serde_json::from_str(&s2).unwrap();
        assert!(matches!(back2, UplinkMsg::AudioVad { speaking: true, .. }));
    }
}
