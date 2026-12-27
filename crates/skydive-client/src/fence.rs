use skydive_proto::{NackReason, WindowFingerprint};
use std::process::Command;
use std::sync::{Arc, Mutex};

pub trait WindowProbe: Send + Sync {
    fn current_window(&self) -> WindowFingerprint;
}

/// macOS 原生前台窗口探针（通过 AppleScript System Events 读取前台进程与窗口标题）
pub struct MacOsWindowProbe;

impl WindowProbe for MacOsWindowProbe {
    fn current_window(&self) -> WindowFingerprint {
        let script = r#"
tell application "System Events"
    set frontApp to first application process whose frontmost is true
    set appName to name of frontApp
    set winTitle to ""
    try
        set winTitle to name of front window of frontApp
    end try
    return appName & "::" & winTitle
end tell
"#;
        if let Ok(out) = Command::new("osascript").args(["-e", script]).output() {
            if out.status.success() {
                let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if let Some((app, title)) = raw.split_once("::") {
                    return WindowFingerprint::new(app, title);
                }
            }
        }
        WindowFingerprint::new("macOS", "Desktop")
    }
}

/// 可控仿真窗口探针（用于 E2E 精确模拟「指令在途期间窗口突切」）
#[derive(Clone)]
pub struct SimulatedWindowProbe {
    inner: Arc<Mutex<WindowFingerprint>>,
}

impl SimulatedWindowProbe {
    pub fn new(initial: WindowFingerprint) -> Self {
        Self {
            inner: Arc::new(Mutex::new(initial)),
        }
    }

    pub fn switch_window(&self, next: WindowFingerprint) {
        *self.inner.lock().unwrap() = next;
    }
}

impl WindowProbe for SimulatedWindowProbe {
    fn current_window(&self) -> WindowFingerprint {
        self.inner.lock().unwrap().clone()
    }
}

/// 端侧坐标栅栏（Coordinate-Fencing）：在本地注入动作前拦截陈旧窗口或越界操作
pub struct CoordinateFence {
    pub lock_window_substring: Option<String>,
}

impl CoordinateFence {
    pub fn new(lock_window_substring: Option<String>) -> Self {
        Self {
            lock_window_substring,
        }
    }

    pub fn verify(
        &self,
        expected_win_id: Option<&str>,
        current_win: &WindowFingerprint,
    ) -> Result<(), NackReason> {
        // 1. 若启用了测试窗口锁定（--lock-window），确保只在该窗口内执行
        if let Some(lock_sub) = &self.lock_window_substring {
            let cur_lower = current_win.win_id.to_lowercase();
            if !cur_lower.contains(&lock_sub.to_lowercase()) {
                return Err(NackReason::WindowLockMismatch);
            }
        }

        // 2. 核对云端决策时的预期前台窗口是否仍与当前一致（防 200ms 延迟错点）
        if let Some(expected) = expected_win_id {
            if !expected.is_empty() && expected != current_win.win_id {
                return Err(NackReason::StaleWindow);
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_stale_window() {
        let fence = CoordinateFence::new(None);
        let cur = WindowFingerprint::new("SystemUpdate", "Alert");
        assert_eq!(
            fence.verify(Some("Chrome::Docs"), &cur),
            Err(NackReason::StaleWindow)
        );
    }

    #[test]
    fn enforces_window_lock() {
        let fence = CoordinateFence::new(Some("Notes".into()));
        let cur = WindowFingerprint::new("Safari", "News");
        assert_eq!(
            fence.verify(Some("Safari::News"), &cur),
            Err(NackReason::WindowLockMismatch)
        );
    }

    #[test]
    fn allows_matching_locked_window() {
        let fence = CoordinateFence::new(Some("Notes".into()));
        let cur = WindowFingerprint::new("Notes", "Scratchpad");
        assert_eq!(fence.verify(Some("Notes::Scratchpad"), &cur), Ok(()));
    }
}
