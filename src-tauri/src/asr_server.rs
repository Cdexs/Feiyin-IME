//! 设置界面「连识别服务」配对后端（语音页「连识别服务」档位，设计 §8.2 / §8.3 / §8.5）。
//!
//! FLASH-P3-A（DEC-114）：本机当识别服务的「识别服务」页（总开关 / 外网地址 / 暂停 / 添加终端 / 撤销 /
//! 会话记录）随本机识别服务删除 —— 识别服务已是独立应用 flashasr，有自己的管理界面。
//! 只保留本机作为「终端」连识别服务的 `asr_remote_*` 命令。

use serde::Serialize;

use crate::asr_shared::remote::{
    is_valid_pair_code, is_valid_user_id, LocalUseError, NetMode, RemotePairing,
};
use crate::asr_shared::tls_pin::{self, VoiceprintResetCheck};
use crate::asr_shared::ws_rpc;
use std::time::{Duration, Instant};

const ERR_IO: &str = "io";

/// 设置界面的探测 / 配对 / 测试超时（用户在点按钮等结果）。
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const ERR_UNREACHABLE: &str = "unreachable";
const ERR_FINGERPRINT: &str = "fingerprint_mismatch";
const ERR_NO_LOCAL: &str = "no_local";

/// 语音页看到的配对状态（key 不回传界面）。
#[derive(Serialize)]
pub struct RemoteView {
    pub paired: bool,
    pub bound: bool,
    pub needs_user_id: bool,
    pub lan: String,
    pub wan: String,
    pub fingerprint: String,
    pub mode: NetMode,
    pub user_id: String,
    pub device_name: String,
    /// 名称留空时实际发送的计算机名（输入框占位提示用）。
    pub computer_name: String,
    /// FLASH-P3-C：连的是本机 flashasr（语音页据此显示「本机」还是哪台电脑）。
    pub local: bool,
}

fn remote_view(p: &RemotePairing) -> RemoteView {
    RemoteView {
        paired: p.is_paired(),
        bound: p.bound,
        needs_user_id: p.has_legacy_credentials(),
        lan: p.lan.clone(),
        wan: p.wan.clone(),
        fingerprint: p.fingerprint.clone(),
        mode: p.mode,
        user_id: p.user_id.clone(),
        device_name: p.device_name.clone(),
        computer_name: crate::asr_shared::remote::computer_name(),
        local: p.local,
    }
}

fn prepare_remote_pairing(
    mut candidate: RemotePairing,
    user_id: &str,
    device_name: Option<String>,
) -> Result<RemotePairing, String> {
    let uid = user_id.trim();
    if !is_valid_user_id(uid) {
        return Err("invalid_user_id".to_string());
    }
    let old = RemotePairing::load();
    candidate = candidate.adopt_identity(&old).map_err(|_| ERR_IO.to_string())?;
    candidate.user_id = uid.to_string();
    if let Some(name) = device_name {
        candidate.device_name = name.trim().to_string();
    }
    if old.local {
        candidate.mode = NetMode::Auto;
    }
    candidate.local = false;
    Ok(candidate)
}

async fn bind_and_save_remote(
    mut pairing: RemotePairing,
    pair_code: String,
) -> Result<RemoteView, String> {
    let code = pair_code.trim().to_string();
    if !is_valid_pair_code(&code) {
        return Err("invalid_pair_code".to_string());
    }
    let saved = tauri::async_runtime::spawn_blocking(move || -> Result<RemotePairing, String> {
        ws_rpc::pair_terminal(&pairing, &code, PROBE_TIMEOUT).map_err(|e| e.ui_code())?;
        pairing.bound = true;
        pairing.save().map_err(|_| ERR_IO.to_string())?;
        let _ = crate::wordbook::sync_wordbook_with_pairing(&pairing);
        Ok(pairing)
    })
    .await
    .map_err(|_| ERR_IO.to_string())??;
    Ok(remote_view(&saved))
}

#[tauri::command]
pub fn asr_remote_get() -> RemoteView {
    remote_view(&RemotePairing::load_for_use())
}

#[tauri::command]
pub fn asr_local_detect() -> bool {
    crate::asr_shared::remote::local_flashasr_pairing().is_some()
}

/// FLASH-P3-C + API.md §3.3/§3.4：用户填写 user_id 并确认连接本机 flashasr（免配对码）。
#[tauri::command]
pub async fn asr_local_use(
    user_id: String,
    device_name: Option<String>,
) -> Result<RemoteView, String> {
    let p = tauri::async_runtime::spawn_blocking(move || {
        let p = RemotePairing::use_local_with_user_id(&user_id, device_name.as_deref()).map_err(
            |e| match e {
                LocalUseError::NoLocal => ERR_NO_LOCAL.to_string(),
                LocalUseError::InvalidUserId => "invalid_user_id".to_string(),
                LocalUseError::Io(_) => ERR_IO.to_string(),
            },
        )?;
        let _ = crate::wordbook::sync_wordbook_with_pairing(&p);
        Ok::<RemotePairing, String>(p)
    })
    .await
    .map_err(|_| ERR_IO.to_string())??;
    Ok(remote_view(&p))
}

#[derive(Serialize)]
pub struct ConnectionState {
    pub ready: bool,
    pub local_available: bool,
}

#[tauri::command]
pub fn asr_connection_state(asr_model: String, api_key: String) -> ConnectionState {
    ConnectionState {
        ready: crate::asr_shared::remote::connection_ready_now(&asr_model, &api_key),
        local_available: asr_local_detect(),
    }
}

#[tauri::command]
pub fn asr_launch_wizard() -> bool {
    std::env::args().any(|a| a == "--wizard")
}

/// 粘贴连接码配对（带 user_id 与 6 位数字 pair_code，立即发 pair-terminal 校验绑定）。
#[tauri::command]
pub async fn asr_remote_pair_code(
    code: String,
    user_id: String,
    pair_code: String,
    device_name: Option<String>,
) -> Result<RemoteView, String> {
    let p = RemotePairing::from_pair_uri(&code).map_err(|e| e.code().to_string())?;
    let prepared = prepare_remote_pairing(p, &user_id, device_name)?;
    bind_and_save_remote(prepared, pair_code).await
}

#[derive(Serialize)]
pub struct Probed {
    pub fingerprint: String,
    pub endpoint: String,
}

/// 手输第一步：校验输入 + 连上去取对方证书指纹，交给用户确认。
#[tauri::command]
pub async fn asr_remote_probe(lan: String, wan: String, key: String) -> Result<Probed, String> {
    let p = RemotePairing::manual(&lan, &wan, &key, "").map_err(|e| e.code().to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut auto = p;
        auto.mode = NetMode::Auto;
        auto.candidates()
            .into_iter()
            .find_map(|(ep, _)| {
                tls_pin::probe_fingerprint(ep, PROBE_TIMEOUT)
                    .ok()
                    .map(|fingerprint| Probed {
                        fingerprint,
                        endpoint: ep.to_string(),
                    })
            })
            .ok_or_else(|| ERR_UNREACHABLE.to_string())
    })
    .await
    .map_err(|_| ERR_IO.to_string())?
}

/// 手输第二步：用户确认指纹并带 user_id + 6 位数字 pair_code 立即绑定保存。
#[tauri::command]
pub async fn asr_remote_pair_manual(
    lan: String,
    wan: String,
    key: String,
    fingerprint: String,
    user_id: String,
    pair_code: String,
    device_name: Option<String>,
) -> Result<RemoteView, String> {
    if fingerprint.trim().is_empty() {
        return Err("bad_fingerprint".to_string());
    }
    let p =
        RemotePairing::manual(&lan, &wan, &key, &fingerprint).map_err(|e| e.code().to_string())?;
    let prepared = prepare_remote_pairing(p, &user_id, device_name)?;
    bind_and_save_remote(prepared, pair_code).await
}

/// 改内外网模式 / 本机名称（`mode`: `auto` / `lan` / `wan`）。
#[tauri::command]
pub fn asr_remote_update(mode: NetMode, device_name: String) -> Result<RemoteView, String> {
    let mut p = RemotePairing::load();
    p.mode = mode;
    p.device_name = device_name.trim().to_string();
    p.save().map_err(|_| ERR_IO.to_string())?;
    Ok(remote_view(&p))
}

#[derive(Serialize)]
pub struct Tested {
    pub net: String,
    pub ms: u64,
    #[serde(flatten)]
    pub status: tls_pin::ServerStatus,
}

/// 测试连接：检查证书指纹、Bearer key、protocol 兼容性与暂停状态，返回延迟与会话余量。
#[tauri::command]
pub async fn asr_remote_test() -> Result<Tested, String> {
    let p = RemotePairing::load_for_use();
    if !p.is_paired() {
        return Err("not_paired".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let t0 = Instant::now();
        let (status, net) =
            ws_rpc::check_status_with_protocol(&p, PROBE_TIMEOUT).map_err(|e| e.ui_code())?;
        if status.paused {
            return Err("ServicePaused".to_string());
        }
        Ok(Tested {
            net: net.to_string(),
            ms: t0.elapsed().as_millis() as u64,
            status,
        })
    })
    .await
    .map_err(|_| ERR_IO.to_string())?
}

/// FLASH-P3-C：flashasr 服务状态。
#[derive(Serialize)]
pub struct ServerStatusView {
    pub net: String,
    #[serde(flatten)]
    pub status: tls_pin::ServerStatus,
}

/// FLASH-P3-C / API.md §7.1：调 flashasr `GET /v1/status` 并校对 `protocol` 版本。
#[tauri::command]
pub async fn asr_remote_status() -> Result<ServerStatusView, String> {
    let p = RemotePairing::load_for_use();
    if !p.is_paired() {
        return Err("not_paired".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let (status, net) =
            ws_rpc::check_status_with_protocol(&p, PROBE_TIMEOUT).map_err(|e| e.ui_code())?;
        Ok(ServerStatusView {
            net: net.to_string(),
            status,
        })
    })
    .await
    .map_err(|_| ERR_IO.to_string())?
}

/// API.md §7.2：清空当前 `user_id` 声纹（同用户多台终端共享），之后从零累积。
#[tauri::command]
pub async fn asr_reset_voiceprint() -> Result<(), String> {
    let p = RemotePairing::load_for_use();
    if !p.is_paired() {
        return Err("not_paired".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        for (ep, _) in p.candidates() {
            match tls_pin::reset_voiceprint(ep, &p.fingerprint, &p.key, PROBE_TIMEOUT) {
                Ok(VoiceprintResetCheck::Ok) => return Ok(()),
                Ok(VoiceprintResetCheck::FingerprintMismatch) => {
                    return Err(ERR_FINGERPRINT.to_string());
                }
                Ok(VoiceprintResetCheck::Rejected(_, code)) if !code.is_empty() => return Err(code),
                Ok(VoiceprintResetCheck::Rejected(401, _)) => return Err("InvalidKey".to_string()),
                Ok(VoiceprintResetCheck::Rejected(..)) | Err(_) => {}
            }
        }
        Err(ERR_UNREACHABLE.to_string())
    })
    .await
    .map_err(|_| ERR_IO.to_string())?
}
