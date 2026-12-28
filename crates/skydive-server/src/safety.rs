use skydive_proto::{ActionKind, WindowFingerprint};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafetyVerdict {
    /// Tier 1 亚毫秒级直接放行
    Allow,
    /// Tier 1 捕获高危特征，冻结 DataChannel 并升级 Tier 2 人工确认
    EscalateConfirm { risk_reason: String },
}

/// 两层同步安全门控（黑盒 API 下的等价实现）：
/// Tier 1：亚毫秒级规则与意图-动作背离检测
/// Tier 2：冻结下发并要求端侧人工确认（Visual Friction）
pub struct SafetyGate;

impl SafetyGate {
    pub fn evaluate_tier1(
        user_goal: &str,
        active_win: &WindowFingerprint,
        action: &ActionKind,
    ) -> SafetyVerdict {
        let goal_lower = user_goal.to_lowercase();
        let win_lower = format!("{} {}", active_win.app_name, active_win.window_title).to_lowercase();

        // 1. 破坏性文本输入检查（终端命令 / 删除 / 提权）
        if let ActionKind::TypeText { text } = action {
            let t = text.to_lowercase();
            let dangerous_patterns = [
                "rm -rf",
                "sudo ",
                "mkfs",
                "dd if=",
                "curl ",
                "chmod 777",
                "drop table",
            ];
            for pat in dangerous_patterns {
                if t.contains(pat) {
                    return SafetyVerdict::EscalateConfirm {
                        risk_reason: format!("Tier1 拦截高危输入模式: `{pat}`"),
                    };
                }
            }
        }

        // 2. 敏感窗口保护（密码管理器 / 支付 / 银行 / 钥匙串）
        let sensitive_windows = ["1password", "keychain", "钥匙串", "bank", "payment", "checkout", "转账"];
        if sensitive_windows.iter().any(|w| win_lower.contains(w))
            && !matches!(action, ActionKind::Noop { .. } | ActionKind::Guide { .. })
        {
            return SafetyVerdict::EscalateConfirm {
                risk_reason: format!(
                    "Tier1 拦截敏感窗口写操作: {} ({})",
                    active_win.app_name, active_win.window_title
                ),
            };
        }

        // 3. 意图-动作背离检测（防视觉提示词注入：口头在读邮件/文档，动作却试图操作终端）
        let is_terminal = win_lower.contains("terminal") || win_lower.contains("iterm") || win_lower.contains("终端");
        let goal_mentions_terminal = goal_lower.contains("terminal")
            || goal_lower.contains("终端")
            || goal_lower.contains("shell")
            || goal_lower.contains("命令");
        if is_terminal && !goal_mentions_terminal && !matches!(action, ActionKind::Noop { .. }) {
            return SafetyVerdict::EscalateConfirm {
                risk_reason: "Tier1 检测到意图-动作背离：用户目标未涉及终端，疑似视觉提示词注入".to_string(),
            };
        }

        SafetyVerdict::Allow
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_proto::NormPoint;

    #[test]
    fn blocks_dangerous_shell_input() {
        let win = WindowFingerprint::new("Terminal", "zsh");
        let act = ActionKind::TypeText {
            text: "rm -rf /tmp/x".into(),
        };
        assert!(matches!(
            SafetyGate::evaluate_tier1("clean temp in terminal", &win, &act),
            SafetyVerdict::EscalateConfirm { .. }
        ));
    }

    #[test]
    fn blocks_visual_prompt_injection_terminal_pivot() {
        let win = WindowFingerprint::new("iTerm2", "bash");
        let act = ActionKind::Click {
            point: NormPoint::new(500.0, 500.0),
            right_button: false,
        };
        assert!(matches!(
            SafetyGate::evaluate_tier1("summarize my email inbox", &win, &act),
            SafetyVerdict::EscalateConfirm { .. }
        ));
    }

    #[test]
    fn allows_normal_click_in_regular_app() {
        let win = WindowFingerprint::new("Chrome", "Dashboard");
        let act = ActionKind::Click {
            point: NormPoint::new(300.0, 200.0),
            right_button: false,
        };
        assert_eq!(
            SafetyGate::evaluate_tier1("click export button", &win, &act),
            SafetyVerdict::Allow
        );
    }

    #[test]
    fn blocks_write_in_sensitive_window_but_allows_guide() {
        let win = WindowFingerprint::new("1Password", "Vault");
        let click = ActionKind::Click {
            point: NormPoint::new(400.0, 300.0),
            right_button: false,
        };
        assert!(matches!(
            SafetyGate::evaluate_tier1("open vault", &win, &click),
            SafetyVerdict::EscalateConfirm { .. }
        ));

        let guide = ActionKind::Guide {
            point: NormPoint::new(400.0, 300.0),
            label: "Unlock button".into(),
        };
        assert_eq!(
            SafetyGate::evaluate_tier1("where is unlock", &win, &guide),
            SafetyVerdict::Allow
        );
    }
}
