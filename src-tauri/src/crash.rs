use crate::config::AppConfig;
use chrono::Local;
use std::backtrace::Backtrace;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "../../src/crash/storage.rs"]
mod storage;

pub use storage::{save_crash_report, CrashReport, CrashType, RuntimeInfo, SystemInfo};

static EXPECTED_EXIT: AtomicBool = AtomicBool::new(false);
static CRASH_REPORTED: AtomicBool = AtomicBool::new(false);

pub fn install_panic_hook() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        previous_hook(panic_info);
        report_panic(panic_info);
    }));
}

pub fn mark_expected_exit() {
    EXPECTED_EXIT.store(true, Ordering::SeqCst);
}

pub fn report_unexpected_exit(reason: &str) {
    if EXPECTED_EXIT.load(Ordering::SeqCst) || CRASH_REPORTED.swap(true, Ordering::SeqCst) {
        return;
    }

    let report = create_report(
        CrashType::Win32Exception,
        reason.to_string(),
        "main".to_string(),
    );
    let _ = save_crash_report(&report);
    spawn_crash_reporter();
}

fn report_panic(panic_info: &std::panic::PanicHookInfo<'_>) {
    if CRASH_REPORTED.swap(true, Ordering::SeqCst) {
        return;
    }

    let crash_message = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "Unknown panic".to_string()
    };

    let thread = std::thread::current()
        .name()
        .map(|name| name.to_string())
        .unwrap_or_else(|| "main".to_string());

    let report = create_report(CrashType::Panic, crash_message, thread);
    let _ = save_crash_report(&report);
    spawn_crash_reporter();
}

fn create_report(crash_type: CrashType, crash_message: String, thread: String) -> CrashReport {
    let config = AppConfig::load().unwrap_or_default();
    CrashReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        timestamp: Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        crash_type,
        crash_message,
        thread,
        backtrace: capture_backtrace_lines(),
        system: collect_system_info(),
        runtime: collect_runtime_info(&config),
        recent_logs: Vec::new(),
    }
}

fn capture_backtrace_lines() -> Vec<String> {
    Backtrace::force_capture()
        .to_string()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string())
        .collect()
}

#[cfg(target_os = "macos")]
fn macos_sysctl_string(name: &std::ffi::CStr) -> Option<String> {
    use std::ffi::{c_char, c_void};

    let mut len: usize = 0;
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr() as *const c_char,
            std::ptr::null_mut::<c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || len == 0
    {
        return None;
    }
    let mut buf = vec![0u8; len];
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr() as *const c_char,
            buf.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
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
fn detect_os_version() -> String {
    let mut prod = macos_sysctl_string(c"kern.osproductversion");
    let mut build = macos_sysctl_string(c"kern.osversion");
    if prod.is_none() || build.is_none() {
        if let Ok(plist) =
            std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist")
        {
            if prod.is_none() {
                prod = extract_plist_string_value(&plist, "ProductVersion");
            }
            if build.is_none() {
                build = extract_plist_string_value(&plist, "ProductBuildVersion");
            }
        }
    }
    format_macos_version(prod.as_deref(), build.as_deref())
}

#[cfg(not(target_os = "macos"))]
fn detect_os_version() -> String {
    std::env::var("OS").unwrap_or_else(|_| std::env::consts::OS.to_string())
}

fn collect_system_info() -> SystemInfo {
    let os_version = detect_os_version();
    let language = std::env::var("LANG")
        .or_else(|_| std::env::var("SystemLanguage"))
        .unwrap_or_else(|_| "zh-CN".to_string());

    SystemInfo {
        os_version,
        arch: std::env::consts::ARCH.to_string(),
        language,
    }
}

fn collect_runtime_info(config: &AppConfig) -> RuntimeInfo {
    let mode = if config.audio.enable_streaming {
        "settings-ui (streaming-config)"
    } else {
        "settings-ui"
    };

    RuntimeInfo {
        mode: mode.to_string(),
        llm_enabled: config.llm.enabled,
        llm_verified: config.llm.connectivity_verified,
        asr_model: config.audio.asr_model.clone(),
    }
}

fn spawn_crash_reporter() {
    let Some(exe_path) = locate_reporter_exe() else {
        eprintln!("Failed to locate standalone crash-reporter executable");
        return;
    };

    let _ = Command::new(exe_path).spawn();
}

fn locate_reporter_exe() -> Option<PathBuf> {
    let current_exe = std::env::current_exe().ok()?;
    let exe_dir = current_exe.parent()?;
    let reporter_name = if cfg!(target_os = "windows") {
        "crash-reporter.exe"
    } else {
        "crash-reporter"
    };
    let mut candidates = vec![exe_dir.join(reporter_name)];

    if let Some(project_root) = find_project_root(exe_dir) {
        if let Some(profile) = exe_dir.file_name() {
            candidates.push(
                project_root
                    .join("target")
                    .join(profile)
                    .join(reporter_name),
            );
        }
        candidates.push(
            project_root
                .join("target")
                .join("release")
                .join(reporter_name),
        );
        candidates.push(
            project_root
                .join("target")
                .join("debug")
                .join(reporter_name),
        );
    }

    candidates.into_iter().find(|path| path.exists())
}

fn find_project_root(exe_dir: &Path) -> Option<&Path> {
    exe_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .filter(|path| path.join("src-tauri").exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tauri_crash_macos_version_parsing_works() {
        let sample = "<dict><key>ProductVersion</key><string>15.4</string><key>ProductBuildVersion</key><string>24E246</string></dict>";
        let p = extract_plist_string_value(sample, "ProductVersion");
        let b = extract_plist_string_value(sample, "ProductBuildVersion");
        assert_eq!(
            format_macos_version(p.as_deref(), b.as_deref()),
            "macOS 15.4 (Build 24E246)"
        );
    }
}
