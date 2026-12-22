// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[allow(dead_code)]
#[path = "../../src/asr_shared/mod.rs"]
mod asr_shared;
mod asr_server; // ASR-SERVER-491 S8 / FLASH-P3-A：只剩「连识别服务」配对命令
mod audio;
mod config;
mod crash;
mod i18n;
mod llm;
mod overlay;
mod qwen3;
mod shortcuts; // SC-LLM-485 / SC-PUNCT-486
mod usage; // STATS-475
mod version_check;
mod wordbook;

use audio::get_input_devices;
use config::{AppConfig, LlmConfig};
use llm::LlmClient;
use tauri::Manager;

#[tauri::command]
fn get_config() -> Result<AppConfig, String> {
    AppConfig::load().map_err(|e| e.to_string())
}

#[tauri::command]
fn save_config(config: AppConfig) -> Result<(), String> {
    // SC-LLM-485：记下自己写入的内容，配置监视线程不把它当外部改动回推。
    shortcuts::save_config_tracked(&config).map_err(|e| e.to_string())
}

#[tauri::command]
async fn test_llm_connection(config: LlmConfig) -> Result<String, String> {
    let client = LlmClient::new(config);
    client.probe().await.map_err(|e| e.to_string())
}

#[tauri::command]
fn get_audio_devices() -> Result<Vec<String>, String> {
    get_input_devices().map_err(|e| e.to_string())
}

#[tauri::command]
#[cfg(target_os = "windows")]
fn check_hotkey_available(vk_code: u32, modifiers: u32) -> bool {
    // polling 路径�?VK 码（右侧修饰键变体）无法通过 RegisterHotKey 检测，视为可用
    if matches!(vk_code, 0xA0..=0xA5) {
        return true;
    }
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
        MOD_SHIFT, MOD_WIN,
    };
    let mut flags = HOT_KEY_MODIFIERS(0);
    if modifiers & 0x0001 != 0 {
        flags |= MOD_ALT;
    }
    if modifiers & 0x0002 != 0 {
        flags |= MOD_CONTROL;
    }
    if modifiers & 0x0004 != 0 {
        flags |= MOD_SHIFT;
    }
    if modifiers & 0x0008 != 0 {
        flags |= MOD_WIN;
    }
    flags |= MOD_NOREPEAT;
    const TEST_ID: i32 = 9998;
    unsafe {
        let ok = RegisterHotKey(HWND::default(), TEST_ID, flags, vk_code).is_ok();
        if ok {
            let _ = UnregisterHotKey(HWND::default(), TEST_ID);
        }
        ok
    }
}

/// 检查给定组合是否与 macOS 系统高冲突快捷键撞车（纯函数，单键一概放行）。
fn is_macos_hotkey_available(vk_code: u32, modifiers: u32) -> bool {
    if modifiers == 0 {
        return true;
    }
    match (modifiers, vk_code) {
        // Cmd+Space (Spotlight), Cmd+Tab, Cmd+`, Cmd+Q/W/H/M
        (0x0008, 0x20 | 0x09 | 0xC0 | 0x51 | 0x57 | 0x48 | 0x4D) => false,
        // Cmd+Shift+3/4/5 (Screenshot)
        (0x000C, 0x33 | 0x34 | 0x35) => false,
        // Ctrl+Space (Input source)
        (0x0002, 0x20) => false,
        // Ctrl+Cmd+Q (Lock screen) / Ctrl+Cmd+F (Fullscreen)
        (0x000A, 0x51 | 0x46) => false,
        _ => true,
    }
}

#[tauri::command]
#[cfg(target_os = "macos")]
fn check_hotkey_available(vk_code: u32, modifiers: u32) -> bool {
    is_macos_hotkey_available(vk_code, modifiers)
}

#[tauri::command]
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn check_hotkey_available(_vk_code: u32, _modifiers: u32) -> bool {
    true
}

/// ASR-QWEN3-UI-001 / ASR-041-B / ASR-055: verify that the provided online ASR API key
/// can authenticate to the ASR WebSocket endpoint. Returns a short success
/// string or an error message suitable for display in the settings UI.
///
/// ASR-055: previously passed empty strings for url/model (leftover from ASR-041-B
/// rename), causing 100% failure with "invalid WebSocket URL". Now reads real config
/// and uses the Inference API protocol (model in payload, not URL query) matching
/// production (`src/transcription/qwen_inference.rs`).
#[tauri::command]
async fn test_qwen3_asr_connection(api_key: String) -> Result<String, String> {
    let cfg = AppConfig::load().map_err(|e| format!("加载配置失败：{e}"))?;
    qwen3::test_qwen3_asr_connection(
        api_key,
        &cfg.audio.asr_online_url,
        &cfg.audio.asr_online_model,
    )
    .await
}

// FLASH-P3-A：`check_accuracy_model_ready`（本地精解模型就位检测，供模型下载引导）随本地模型删除。

#[cfg(target_os = "windows")]
fn is_main_process_running() -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return false;
        };

        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        let mut found = false;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&ch| ch == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case("feiyin-ime.exe") {
                    found = true;
                    break;
                }

                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }

        let _ = CloseHandle(snapshot);
        found
    }
}

#[cfg(target_os = "macos")]
fn single_instance_lock_path() -> std::path::PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("feiyin-ime")
        .join("instance.lock")
}

#[cfg(target_os = "macos")]
fn is_instance_lock_held(lock_path: &std::path::Path) -> bool {
    use std::os::fd::AsRawFd;

    if !lock_path.exists() {
        return false;
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
    else {
        return false;
    };
    let fd = file.as_raw_fd();
    let ret = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if ret == 0 {
        unsafe { libc::flock(fd, libc::LOCK_UN) };
        false
    } else {
        let err = std::io::Error::last_os_error().raw_os_error();
        err == Some(libc::EWOULDBLOCK) || err == Some(libc::EAGAIN)
    }
}

#[cfg(target_os = "macos")]
fn proc_table_has_main_binary() -> bool {
    extern "C" {
        fn proc_listallpids(buffer: *mut std::ffi::c_void, buffersize: libc::c_int) -> libc::c_int;
        fn proc_pidpath(
            pid: libc::c_int,
            buffer: *mut std::ffi::c_void,
            buffersize: u32,
        ) -> libc::c_int;
    }

    let self_pid = unsafe { libc::getpid() };
    let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return false;
    }
    let mut pids = vec![0i32; (count as usize).saturating_add(64)];
    let bytes = (pids.len() * std::mem::size_of::<i32>()) as libc::c_int;
    let actual_bytes = unsafe { proc_listallpids(pids.as_mut_ptr() as *mut std::ffi::c_void, bytes) };
    if actual_bytes <= 0 {
        return false;
    }
    let actual_count = (actual_bytes as usize) / std::mem::size_of::<i32>();
    let mut path_buf = [0u8; 4096];
    for &pid in pids.iter().take(actual_count) {
        if pid <= 0 || pid == self_pid {
            continue;
        }
        let n = unsafe {
            proc_pidpath(
                pid,
                path_buf.as_mut_ptr() as *mut std::ffi::c_void,
                path_buf.len() as u32,
            )
        };
        if n <= 0 {
            continue;
        }
        if let Ok(path) = std::str::from_utf8(&path_buf[..n as usize]) {
            if path.rsplit('/').next() == Some("feiyin-ime") {
                return true;
            }
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn is_main_process_running() -> bool {
    is_instance_lock_held(&single_instance_lock_path()) || proc_table_has_main_binary()
}

fn main() {
    // BUG-QWEN3-CRYPTO-001: 进程级 rustls ring provider 安装（任何 TLS 使用之前）
    // 重复安装返回 Err 属正常（幂等容忍），不得 unwrap
    let _ = rustls::crypto::ring::default_provider().install_default();

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if !is_main_process_running() {
        std::process::exit(1);
    }

    crash::install_panic_hook();

    let app = tauri::Builder::default()
        .setup(|_app| {
            // SC-LLM-485：主程序（快捷方式切开关）改了 config.toml ⇒ 推 `config-changed` 让界面刷新。
            shortcuts::spawn_config_watcher(_app.handle().clone());

            if let Some(main) = _app.get_webview_window("main") {
                let _ = main.set_maximizable(false);
                if let Ok(icon) =
                    tauri::image::Image::from_bytes(include_bytes!("../icons/128x128.png"))
                {
                    let _ = main.set_icon(icon);
                }
            }

            // MAC-013: macOS 透明 Overlay 配置
            // macOS 上 WebView 窗口默认有阴影，需要显式移除以确保 overlay 完全透明
            #[cfg(target_os = "macos")]
            {
                if let Some(overlay) = _app.get_webview_window("overlay") {
                    let _ = overlay.set_shadow(false);
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = _app;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            test_llm_connection,
            test_qwen3_asr_connection,
            get_audio_devices,
            check_hotkey_available,
            shortcuts::set_shortcut_capture,
            version_check::get_version_info,
            version_check::force_check_latest_version,
            version_check::open_url_in_browser,
            wordbook::get_wordbook_entries,
            wordbook::get_wordbook_stats,
            wordbook::add_wordbook_entry,
            wordbook::delete_wordbook_entry_by_id,
            wordbook::sync_wordbook,
            usage::get_usage_week,
            asr_server::asr_remote_get,
            asr_server::asr_remote_pair_code,
            asr_server::asr_remote_probe,
            asr_server::asr_remote_pair_manual,
            asr_server::asr_remote_update,
            asr_server::asr_remote_test,
            asr_server::asr_remote_status, // FLASH-P3-C
            asr_server::asr_reset_voiceprint,
            asr_server::asr_local_detect,
            asr_server::asr_local_use,
            asr_server::asr_connection_state,
            asr_server::asr_launch_wizard,
            overlay::show_recording_overlay,
            overlay::hide_recording_overlay,
            overlay::update_overlay_status
        ])
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }

            if let tauri::WindowEvent::CloseRequested { .. } = event {
                crash::mark_expected_exit();
                if let Some(overlay) = window.app_handle().get_webview_window("overlay") {
                    let _ = overlay.close();
                }
                window.app_handle().exit(0);
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|_app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            crash::report_unexpected_exit(
                "Unexpected settings UI exit (possible WebView2 renderer crash)",
            );
        }
    });
}

#[cfg(test)]
mod macos_hotkey_avail_tests {
    use super::is_macos_hotkey_available;

    #[test]
    fn single_keys_and_non_reserved_combos_are_available() {
        assert!(is_macos_hotkey_available(0x78, 0)); // F9
        assert!(is_macos_hotkey_available(0x5B, 0)); // Left Command
        assert!(is_macos_hotkey_available(0x5C, 0)); // Right Command
        assert!(is_macos_hotkey_available(0xA3, 0)); // Right Ctrl
        assert!(is_macos_hotkey_available(0x4A, 0x0008)); // Cmd+J
        assert!(is_macos_hotkey_available(0x4D, 0x0001)); // Option+M
    }

    #[test]
    fn reserved_macos_system_combos_report_conflict() {
        assert!(!is_macos_hotkey_available(0x20, 0x0008)); // Cmd+Space Spotlight
        assert!(!is_macos_hotkey_available(0x51, 0x0008)); // Cmd+Q
        assert!(!is_macos_hotkey_available(0x09, 0x0008)); // Cmd+Tab
        assert!(!is_macos_hotkey_available(0x34, 0x000C)); // Cmd+Shift+4
        assert!(!is_macos_hotkey_available(0x20, 0x0002)); // Ctrl+Space
    }
}

