//! 崩溃报告模块
//!
//! 提供崩溃信息收集、本地存储，以及拉起独立 crash reporter 的能力。

mod storage;

pub use storage::{save_crash_report, CrashReport, CrashType, RuntimeInfo, SystemInfo};

/// 创建崩溃报告（用于 panic hook）
pub fn create_report_from_panic(
    panic_info: &std::panic::PanicHookInfo<'_>,
    version: &str,
    runtime: RuntimeInfo,
    recent_logs: Vec<String>,
) -> CrashReport {
    use backtrace::Backtrace;
    use chrono::Local;

    // 获取 panic 消息
    let crash_message = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "Unknown panic".to_string()
    };

    // 获取线程名
    let thread = std::thread::current()
        .name()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "main".to_string());

    // 获取堆栈追踪
    let backtrace = Backtrace::new();
    let backtrace_lines: Vec<String> = backtrace
        .frames()
        .iter()
        .flat_map(|frame| {
            frame.symbols().iter().map(|sym| {
                let name = sym
                    .name()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "<unknown>".to_string());
                let file = sym
                    .filename()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| "<unknown>".to_string());
                let line = sym
                    .lineno()
                    .map(|l| l.to_string())
                    .unwrap_or_else(|| "<unknown>".to_string());
                format!("{} @ {}:{}", name, file, line)
            })
        })
        .collect();

    CrashReport {
        version: version.to_string(),
        timestamp: Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        crash_type: CrashType::Panic,
        crash_message,
        thread,
        backtrace: backtrace_lines,
        system: get_system_info(),
        runtime,
        recent_logs,
    }
}

/// 获取系统信息
fn get_system_info() -> SystemInfo {
    // 获取 OS 版本信息
    let os_version = get_windows_version();

    // 获取架构（含 x86_64 / aarch64）
    let arch = std::env::consts::ARCH;

    // 获取系统语言
    let language = std::env::var("LANG").unwrap_or_else(|_| {
        // Windows 默认使用系统区域设置
        std::env::var("SystemLanguage").unwrap_or_else(|_| "zh-CN".to_string())
    });

    SystemInfo {
        os_version,
        arch: arch.to_string(),
        language,
    }
}

/// 获取 Windows 版本信息（通过注册表，Win7 兼容）
#[cfg(target_os = "windows")]
fn get_windows_version() -> String {
    use windows::core::{w, PCWSTR};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    };

    let sub_key = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");

    unsafe {
        let mut h_key = HKEY::default();

        // 打开注册表键
        let result = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub_key.as_ptr()),
            0,
            KEY_READ,
            &mut h_key,
        );

        if result.is_err() {
            return "Windows (version unknown)".to_string();
        }

        // 读取 CurrentBuild 或 BuildLabEx
        let mut buffer: [u16; 256] = [0; 256];
        let mut buf_size = 256u32;
        let build_result = RegQueryValueExW(
            h_key,
            PCWSTR(w!("CurrentBuild").as_ptr()),
            None,
            None,
            Some(buffer.as_mut_ptr() as *mut u8),
            Some(&mut buf_size),
        );

        // 读取 DisplayVersion (如 21H2)
        let mut display_ver: [u16; 64] = [0; 64];
        let mut display_size = 64u32;
        let display_result = RegQueryValueExW(
            h_key,
            PCWSTR(w!("DisplayVersion").as_ptr()),
            None,
            None,
            Some(display_ver.as_mut_ptr() as *mut u8),
            Some(&mut display_size),
        );

        // 关闭键
        let _ = RegCloseKey(h_key);

        let build = if build_result.is_ok() && buf_size > 0 {
            let len = (buf_size / 2) as usize;
            String::from_utf16_lossy(&buffer[..len.saturating_sub(1)]) // 去掉末尾 null
        } else {
            "unknown".to_string()
        };

        let display = if display_result.is_ok() && display_size > 0 {
            let len = (display_size / 2) as usize;
            String::from_utf16_lossy(&display_ver[..len.saturating_sub(1)])
        } else {
            String::new()
        };

        if display.is_empty() {
            format!("Windows Build {}", build)
        } else {
            format!("Windows {} (Build {})", display, build)
        }
    }
}

#[cfg(target_os = "macos")]
fn sysctl_string(name: &std::ffi::CStr) -> Option<String> {
    use std::ffi::{c_char, c_int, c_void};

    extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *const c_void,
            newlen: usize,
        ) -> c_int;
    }

    let mut len: usize = 0;
    if unsafe { sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null(), 0) }
        != 0
        || len == 0
    {
        return None;
    }
    let mut buf = vec![0u8; len];
    if unsafe {
        sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null(),
            0,
        )
    } != 0
    {
        return None;
    }
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(any(target_os = "macos", test))]
fn extract_plist_string_value(plist_xml: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{}</key>", key);
    let idx = plist_xml.find(&marker)?;
    let rest = &plist_xml[idx + marker.len()..];
    let start_tag = rest.find("<string>")?;
    let after_start = &rest[start_tag + "<string>".len()..];
    let end_tag = after_start.find("</string>")?;
    let value = after_start[..end_tag].trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_system_version_plist(content: &str) -> (Option<String>, Option<String>) {
    (
        extract_plist_string_value(content, "ProductVersion"),
        extract_plist_string_value(content, "ProductBuildVersion"),
    )
}

#[cfg(any(target_os = "macos", test))]
fn format_macos_version(product: Option<&str>, build: Option<&str>) -> String {
    match (
        product.map(str::trim).filter(|s| !s.is_empty()),
        build.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(p), Some(b)) => format!("macOS {} (Build {})", p, b),
        (Some(p), None) => format!("macOS {}", p),
        (None, Some(b)) => format!("macOS (Build {})", b),
        (None, None) => "macOS (unknown)".to_string(),
    }
}

#[cfg(target_os = "macos")]
fn get_windows_version() -> String {
    let mut prod = sysctl_string(c"kern.osproductversion");
    let mut build = sysctl_string(c"kern.osversion");
    if prod.is_none() || build.is_none() {
        if let Ok(plist) =
            std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist")
        {
            let (p, b) = parse_macos_system_version_plist(&plist);
            if prod.is_none() {
                prod = p;
            }
            if build.is_none() {
                build = b;
            }
        }
    }
    format_macos_version(prod.as_deref(), build.as_deref())
}

/// 其他非 Windows / 非 macOS 平台占位。
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn get_windows_version() -> String {
    format!(
        "{} (version detection not implemented)",
        std::env::consts::OS
    )
}

/// 启动独立 crash reporter 进程。
///
/// 如果 reporter 可执行文件不存在，调用方应降级为仅保留本地 crash.json。
pub fn spawn_reporter_process() -> std::io::Result<()> {
    let current_exe = std::env::current_exe()?;
    let reporter_path = current_exe.with_file_name(if cfg!(target_os = "windows") {
        "crash-reporter.exe"
    } else {
        "crash-reporter"
    });

    if !reporter_path.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Crash reporter not found: {}", reporter_path.display()),
        ));
    }

    std::process::Command::new(reporter_path)
        .spawn()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_plist_version_parsing_and_formatting() {
        let sample = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>ProductBuildVersion</key>
    <string>24D70</string>
    <key>ProductName</key>
    <string>macOS</string>
    <key>ProductVersion</key>
    <string>15.3.1</string>
</dict>
</plist>"#;
        let (p, b) = parse_macos_system_version_plist(sample);
        assert_eq!(p.as_deref(), Some("15.3.1"));
        assert_eq!(b.as_deref(), Some("24D70"));
        assert_eq!(
            format_macos_version(p.as_deref(), b.as_deref()),
            "macOS 15.3.1 (Build 24D70)"
        );
        assert_eq!(format_macos_version(Some("14.6"), None), "macOS 14.6");
        assert_eq!(format_macos_version(None, None), "macOS (unknown)");
    }
}
