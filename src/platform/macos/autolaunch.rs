//! macOS Auto-Launch (开机自启) via user LaunchAgents plist.
//!
//! 对齐 `platform::windows::autolaunch` 公开契约：`enable()` / `disable()` / `is_enabled()`。
//! 写入 `~/Library/LaunchAgents/com.feiyin.voice-ime.plist`（Label 对齐 `scripts/Info.plist` 中的
//! `CFBundleIdentifier`）。写入内容幂等，若路径与设置未变则跳过重写；`KeepAlive = false` 保证用户
//! 从状态栏主动退出时不会被 launchd 自动拉起。

use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

const LAUNCH_AGENT_LABEL: &str = "com.feiyin.voice-ime";
const PLIST_FILENAME: &str = "com.feiyin.voice-ime.plist";

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn launch_agent_plist_path_for_home(home: &Path) -> PathBuf {
    home.join("Library").join("LaunchAgents").join(PLIST_FILENAME)
}

fn launch_agent_plist_path() -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Failed to resolve macOS home directory"))?;
    Ok(launch_agent_plist_path_for_home(&home))
}

fn render_launch_agent_plist(label: &str, program: &Path) -> String {
    let esc_label = xml_escape(label);
    let esc_prog = xml_escape(&program.to_string_lossy());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
\t<key>Label</key>\n\
\t<string>{esc_label}</string>\n\
\t<key>ProgramArguments</key>\n\
\t<array>\n\
\t\t<string>{esc_prog}</string>\n\
\t</array>\n\
\t<key>RunAtLoad</key>\n\
\t<true/>\n\
\t<key>KeepAlive</key>\n\
\t<false/>\n\
\t<key>ProcessType</key>\n\
\t<string>Interactive</string>\n\
</dict>\n\
</plist>\n"
    )
}

fn enable_with_paths(plist_path: &Path, exe_path: &Path) -> Result<()> {
    let target_exe = exe_path
        .canonicalize()
        .unwrap_or_else(|_| exe_path.to_path_buf());
    let desired = render_launch_agent_plist(LAUNCH_AGENT_LABEL, &target_exe);
    if let Ok(existing) = std::fs::read_to_string(plist_path) {
        if existing == desired {
            return Ok(());
        }
    }
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(plist_path, desired)?;
    log::info!(
        "macOS LaunchAgent enabled: {} -> {}",
        plist_path.display(),
        target_exe.display()
    );
    Ok(())
}

fn disable_at_path(plist_path: &Path) -> Result<()> {
    if !plist_path.exists() {
        return Ok(());
    }
    std::fs::remove_file(plist_path)?;
    log::info!("macOS LaunchAgent disabled: {}", plist_path.display());
    Ok(())
}

fn is_enabled_at_path(plist_path: &Path) -> bool {
    let Ok(content) = std::fs::read_to_string(plist_path) else {
        return false;
    };
    content.contains("<key>RunAtLoad</key>") && content.contains("<true/>")
}

/// Enable auto-launch on user login via LaunchAgents plist.
pub fn enable() -> Result<()> {
    let exe_path = std::env::current_exe()?;
    let plist_path = launch_agent_plist_path()?;
    enable_with_paths(&plist_path, &exe_path)
}

/// Disable auto-launch on user login by removing LaunchAgents plist.
pub fn disable() -> Result<()> {
    let plist_path = launch_agent_plist_path()?;
    disable_at_path(&plist_path)
}

/// Check if auto-launch LaunchAgent is enabled.
pub fn is_enabled() -> bool {
    launch_agent_plist_path()
        .map(|p| is_enabled_at_path(&p))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_plist_contains_label_exe_and_escapes_xml() {
        let exe = PathBuf::from("/Applications/Feiyin & Test/Contents/MacOS/feiyin-ime");
        let xml = render_launch_agent_plist(LAUNCH_AGENT_LABEL, &exe);
        assert!(xml.contains("<string>com.feiyin.voice-ime</string>"));
        assert!(xml.contains("<string>/Applications/Feiyin &amp; Test/Contents/MacOS/feiyin-ime</string>"));
        assert!(xml.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(xml.contains("<key>KeepAlive</key>\n\t<false/>"));
    }

    #[test]
    fn enable_disable_is_enabled_roundtrip_in_temp_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "feiyin-autolaunch-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let plist = launch_agent_plist_path_for_home(&tmp);
        let exe = PathBuf::from("/Applications/FeiyinIME.app/Contents/MacOS/feiyin-ime");

        assert!(!is_enabled_at_path(&plist));
        enable_with_paths(&plist, &exe).expect("enable should succeed");
        assert!(is_enabled_at_path(&plist));
        // 幂等重调不报错
        enable_with_paths(&plist, &exe).expect("idempotent enable should succeed");
        assert!(is_enabled_at_path(&plist));

        disable_at_path(&plist).expect("disable should succeed");
        assert!(!is_enabled_at_path(&plist));
        // 重复关闭不报错
        disable_at_path(&plist).expect("idempotent disable should succeed");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
