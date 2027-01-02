use anyhow::{anyhow, Result};
use std::process::Command;

#[derive(Debug, Clone, Copy)]
pub struct MacOsPermissions {
    pub screen_recording: bool,
    pub accessibility: bool,
}

#[cfg(target_os = "macos")]
mod native {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGPreflightScreenCaptureAccess() -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub fn AXIsProcessTrusted() -> bool;
    }
}

/// 零弹窗检查当前宿主进程的 macOS 屏幕录制与辅助功能权限（非 macOS 恒返回 true）
pub fn check_permissions() -> MacOsPermissions {
    #[cfg(target_os = "macos")]
    unsafe {
        MacOsPermissions {
            screen_recording: native::CGPreflightScreenCaptureAccess(),
            accessibility: native::AXIsProcessTrusted(),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        MacOsPermissions {
            screen_recording: true,
            accessibility: true,
        }
    }
}

/// 启动前硬校验：缺权限立刻给出可执行的系统设置路径，防止 ffmpeg 静默卡死或 enigo 静默丢弃事件
pub fn ensure_permissions(need_screen: bool, need_live_input: bool) -> Result<()> {
    let perms = check_permissions();
    let mut missing = Vec::new();
    if need_screen && !perms.screen_recording {
        missing.push(
            "缺少「屏幕录制」权限 -> 系统设置 > 隐私与安全性 > 屏幕录制（勾选当前终端/宿主应用并重启）",
        );
    }
    if need_live_input && !perms.accessibility {
        missing.push(
            "缺少「辅助功能」权限 -> 系统设置 > 隐私与安全性 > 辅助功能（勾选当前终端/宿主应用）",
        );
    }
    if !missing.is_empty() {
        return Err(anyhow!(
            "macOS 权限预检未通过（避免采集阻塞或点击失效）：\n  - {}",
            missing.join("\n  - ")
        ));
    }
    Ok(())
}

/// 拉起或置前指定 macOS 应用窗口（例如 "The Bazaar"）
pub fn focus_or_launch_app(app_name: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        // 先尝试激活已运行的进程，失败则通过 open -a 拉起
        let script = format!(
            "tell application \"{}\" to activate",
            app_name.replace('"', "\\\"")
        );
        let out = Command::new("osascript").args(["-e", &script]).output();
        let activated = out.map(|o| o.status.success()).unwrap_or(false);
        if !activated {
            let status = Command::new("open").args(["-a", app_name]).status()?;
            if !status.success() {
                return Err(anyhow!("failed to launch app `{app_name}` via `open -a`"));
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app_name, Command::new("true"));
    }
    Ok(())
}
