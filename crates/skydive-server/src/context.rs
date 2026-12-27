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
