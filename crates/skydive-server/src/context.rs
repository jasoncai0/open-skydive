use crate::sampler::DualScaleFrame;
use skydive_proto::ActionKind;
use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct ActionRecord {
    pub seq: u64,
    pub kind: ActionKind,
    pub rationale: String,
    pub acked: bool,
}

/// 分层上下文与投机回滚管理器：
/// 1. 永久锚点（user_goal）
/// 2. 轻量动作账本（ActionLedger，支持按 last_ack_seq 截断回滚未确认的投机动作）
/// 3. 热视觉窗口（仅保留最近 K 帧，旧视觉帧淘汰以控制 Token）
pub struct SessionContext {
    pub user_goal: String,
    pub hot_frames: VecDeque<DualScaleFrame>,
    pub max_hot_frames: usize,
    pub action_ledger: Vec<ActionRecord>,
    pub next_seq: u64,
    pub last_ack_seq: u64,
    pub interrupted_banner: Option<String>,
}

impl SessionContext {
    pub fn new(max_hot_frames: usize) -> Self {
        Self {
            user_goal: String::new(),
            hot_frames: VecDeque::with_capacity(max_hot_frames + 1),
            max_hot_frames,
            action_ledger: Vec::new(),
            next_seq: 1,
            last_ack_seq: 0,
            interrupted_banner: None,
        }
    }

    pub fn push_hot_frame(&mut self, frame: DualScaleFrame) {
        if self.hot_frames.len() >= self.max_hot_frames {
            self.hot_frames.pop_front();
        }
        self.hot_frames.push_back(frame);
    }

    pub fn record_speculative_action(&mut self, kind: ActionKind, rationale: String) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.action_ledger.push(ActionRecord {
            seq,
            kind,
            rationale,
            acked: false,
        });
        seq
    }

    pub fn mark_acked(&mut self, seq: u64) {
        if seq > self.last_ack_seq {
            self.last_ack_seq = seq;
        }
        for rec in &mut self.action_ledger {
            if rec.seq <= seq {
                rec.acked = true;
            }
        }
    }

    /// Barge-in 或 Nack 时将未 ACK 的投机动作截断回滚，清除脏上下文
    pub fn rollback_to_ack(&mut self, ack_seq: u64, reason: impl Into<String>) -> usize {
        let keep_seq = ack_seq.max(self.last_ack_seq);
        let before = self.action_ledger.len();
        self.action_ledger.retain(|r| r.seq <= keep_seq && r.acked);
        let dropped = before.saturating_sub(self.action_ledger.len());
        self.interrupted_banner = Some(reason.into());
        dropped
    }

    /// 生成极短的文本态动作账本摘要（用于 VLM Prompt 与容灾检查点）
    pub fn ledger_summary(&self) -> String {
        if self.action_ledger.is_empty() {
            return "(no actions executed yet)".to_string();
        }
        self.action_ledger
            .iter()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|r| {
                let st = if r.acked { "ACK" } else { "IN_FLIGHT" };
                format!("#{} [{}] {:?} - {}", r.seq, st, r.kind, r.rationale)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_proto::NormPoint;

    fn dummy_frame(id: u64) -> DualScaleFrame {
        DualScaleFrame {
            frame_id: id,
            diff_score: 10.0,
            global_jpeg_b64: String::new(),
            roi_jpeg_b64: None,
            roi_box: None,
            width: 640,
            height: 360,
        }
    }

    #[test]
    fn hot_window_evicts_oldest_frames() {
        let mut ctx = SessionContext::new(3);
        for i in 1..=6 {
            ctx.push_hot_frame(dummy_frame(i));
        }
        assert_eq!(ctx.hot_frames.len(), 3);
        let ids: Vec<u64> = ctx.hot_frames.iter().map(|f| f.frame_id).collect();
        assert_eq!(ids, vec![4, 5, 6]);
    }

    #[test]
    fn rollback_truncates_only_unacked_speculative_actions() {
        let mut ctx = SessionContext::new(3);
        let s1 = ctx.record_speculative_action(
            ActionKind::Click {
                point: NormPoint::new(100.0, 100.0),
                right_button: false,
            },
            "step1".into(),
        );
        ctx.mark_acked(s1);
        let _s2 = ctx.record_speculative_action(
            ActionKind::TypeText { text: "Q4".into() },
            "speculative step2".into(),
        );
        let _s3 = ctx.record_speculative_action(
            ActionKind::Hotkey {
                keys: vec!["enter".into()],
            },
            "speculative step3".into(),
        );

        let dropped = ctx.rollback_to_ack(s1, "user barge-in");
        assert_eq!(dropped, 2);
        assert_eq!(ctx.action_ledger.len(), 1);
        assert_eq!(ctx.action_ledger[0].seq, s1);
        assert!(ctx.interrupted_banner.as_deref().unwrap().contains("barge-in"));
    }
}
