//! ASR-SERVER-491 S8：本机当「终端」去连另一台电脑的识别服务（`asr-remote.json`，设计 §8.2 / §8.3 / §16.3）。
//!
//! - 配对信息存独立文件，不进 `config.toml`（§8.8）。key 明文要落盘：它是本机连接用的长期凭证（同保存的密码）。
//! - 设备代码：本机第一次配对时随机生成，之后固定（重新配对 / 换服务也沿用），服务端据此绑定 key。
//! - 内网 / 外网：默认「自动」= 两个地址都试、内网优先（§8.3）。

use ring::digest;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use super::pairing::{base32, normalize_key, random_bytes};
/// 识别服务默认端口（TCP；连接码 / 手输地址没写端口时用）。FLASH-P3-A：原定义在服务端设置
/// `settings.rs`（随本机识别服务删除），移到这里。
pub const DEFAULT_PORT: u16 = 7860;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetMode {
    #[default]
    Auto,
    Lan,
    Wan,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemotePairing {
    /// 内网 `主机:端口`（空 = 没有）。
    pub lan: String,
    /// 外网 `主机:端口`（空 = 没有）。
    pub wan: String,
    /// key（已规整：大写、无空白 / 连字符）。
    pub key: String,
    /// 服务端证书指纹（SHA-256 十六进制小写）。每次连接都比对（证书钉扎）。
    pub fingerprint: String,
    pub mode: NetMode,
    /// 用户 ID（1～12 位英文字母开头的大小写字母+数字，跨终端共享词库与声纹的关联 ID）。
    pub user_id: String,
    /// 本机设备代码（首次生成后固定，最长 32 位非空白 ASCII）。
    pub device_id: String,
    /// 本机名称（空 ⇒ 取计算机名）。
    pub device_name: String,
    /// 远程终端是否已通过首次配对绑定（收到 `terminal-paired` 或兼容存量老配置）。
    pub bound: bool,
    /// FLASH-P3-B：连的是本机 flashasr（来自它写的本机配对文件，见 [`local_flashasr_pairing`]）。
    /// 是 ⇒ 每次用前重读那份文件（flashasr 重装 / 改端口后 key、地址、指纹会变）。
    pub local: bool,
}

/// 连接码 / 手输内容不合格的原因（界面按码取 i18n 文案）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairError {
    /// 不是 `flash-asr://pair?` 开头，或版本不认识。
    BadCode,
    /// 内网、外网地址一个都没有 / 格式不对。
    BadAddress,
    MissingKey,
    /// 指纹不是 64 位十六进制。
    BadFingerprint,
    /// 用户 ID 缺失或不符合 `^[A-Za-z][A-Za-z0-9]{0,11}$`。
    InvalidUserId,
    /// 配对码不是 6 位数字。
    InvalidPairCode,
}

impl PairError {
    pub fn code(self) -> &'static str {
        match self {
            Self::BadCode => "bad_code",
            Self::BadAddress => "bad_address",
            Self::MissingKey => "missing_key",
            Self::BadFingerprint => "bad_fingerprint",
            Self::InvalidUserId => "invalid_user_id",
            Self::InvalidPairCode => "invalid_pair_code",
        }
    }
}

/// API.md §3.3：1～12 位大小写字母 + 数字，且必须以英文字母开头（区分大小写）。
pub fn is_valid_user_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 12
        && b[0].is_ascii_alphabetic()
        && b.iter().all(|c| c.is_ascii_alphanumeric())
}

/// API.md §3.3：6 位数字配对码（`000000`～`999999`）。
pub fn is_valid_pair_code(s: &str) -> bool {
    let s = s.trim();
    s.len() == 6 && s.bytes().all(|c| c.is_ascii_digit())
}

/// API.md §3.3：最长 32 位非空白 ASCII 字符。
pub fn is_valid_device_id(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|c| c.is_ascii_graphic())
}

/// 规整 `主机:端口`：去空白；没写端口补默认端口；IPv6 须带方括号。空串 ⇒ `Ok("")`。
pub fn normalize_endpoint(s: &str) -> Result<String, PairError> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    if s.contains(char::is_whitespace) || s.contains('/') {
        return Err(PairError::BadAddress);
    }
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (h, tail) = rest.split_once(']').ok_or(PairError::BadAddress)?;
        let port = match tail.strip_prefix(':') {
            Some(p) => Some(p),
            None if tail.is_empty() => None,
            None => return Err(PairError::BadAddress),
        };
        (format!("[{h}]"), port)
    } else {
        match s.rsplit_once(':') {
            // 两个以上冒号 = 没加方括号的 IPv6，端口有歧义。
            Some((h, _)) if h.contains(':') => return Err(PairError::BadAddress),
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (s.to_string(), None),
        }
    };
    if host.is_empty() || host == "[]" {
        return Err(PairError::BadAddress);
    }
    let port = match port {
        None => DEFAULT_PORT,
        Some(p) => match p.parse::<u16>() {
            Ok(n) if n > 0 => n,
            _ => return Err(PairError::BadAddress),
        },
    };
    Ok(format!("{host}:{port}"))
}

fn normalize_fingerprint(fp: &str) -> Result<String, PairError> {
    let fp: String = fp
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .flat_map(|c| c.to_lowercase())
        .collect();
    if fp.len() == 64 && fp.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(fp)
    } else {
        Err(PairError::BadFingerprint)
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (
            b[i],
            b.get(i + 1).copied().and_then(hex),
            b.get(i + 2).copied().and_then(hex),
        ) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 系统用户目录下的 `device_id` 备份文件路径（Windows: `%APPDATA%\feiyin-ime\device-id`，
/// macOS: `~/Library/Application Support/feiyin-ime/device-id`）。
pub fn device_id_backup_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("feiyin-ime").join("device-id"))
}

fn is_placeholder_serial(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower == "0"
        || lower == "none"
        || lower == "default string"
        || lower == "system serial number"
        || lower.contains("to be filled")
        || lower.contains("o.e.m.")
}

fn hash_device_seed_32(seed: &str) -> String {
    let d = digest::digest(&digest::SHA256, seed.as_bytes());
    d.as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 基于本机 CPU + 主板序列号生成稳定的 32 位十六进制 `device_id`（取不到硬件序列号返回 `None`）。
pub fn hardware_device_id() -> Option<String> {
    static HW_ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HW_ID.get_or_init(read_hardware_device_id).clone()
}

#[cfg(target_os = "windows")]
fn read_hardware_device_id() -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$cpu=(Get-CimInstance Win32_Processor -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty ProcessorId); \
             $mb=(Get-CimInstance Win32_BaseBoard -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty SerialNumber); \
             $guid=(Get-ItemPropertyValue 'HKLM:\\SOFTWARE\\Microsoft\\Cryptography' -Name MachineGuid -ErrorAction SilentlyContinue); \
             Write-Output \"$cpu|$mb|$guid\"",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<&str> = raw.trim().split('|').collect();
    let cpu = parts
        .first()
        .map(|s| s.trim())
        .filter(|s| !is_placeholder_serial(s))
        .unwrap_or("");
    let mb = parts
        .get(1)
        .map(|s| s.trim())
        .filter(|s| !is_placeholder_serial(s))
        .unwrap_or("");
    let guid = parts
        .get(2)
        .map(|s| s.trim())
        .filter(|s| !is_placeholder_serial(s))
        .unwrap_or("");
    if cpu.is_empty() && mb.is_empty() && guid.is_empty() {
        return None;
    }
    let seed = if !cpu.is_empty() && !mb.is_empty() {
        format!("feiyin:cpu={cpu}|mb={mb}")
    } else {
        format!("feiyin:cpu={cpu}|mb={mb}|guid={guid}")
    };
    Some(hash_device_seed_32(&seed))
}

#[cfg(target_os = "macos")]
fn read_hardware_device_id() -> Option<String> {
    let ioreg = std::process::Command::new("ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let extract = |key: &str| -> String {
        ioreg
            .lines()
            .find_map(|line| {
                if line.contains(key) {
                    line.split('=').nth(1).map(|v| {
                        v.trim()
                            .trim_matches('"')
                            .trim()
                            .to_string()
                    })
                } else {
                    None
                }
            })
            .filter(|s| !is_placeholder_serial(s))
            .unwrap_or_default()
    };
    let serial = extract("IOPlatformSerialNumber");
    let uuid = extract("IOPlatformUUID");
    let cpu = std::process::Command::new("sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if serial.is_empty() && uuid.is_empty() {
        return None;
    }
    Some(hash_device_seed_32(&format!(
        "feiyin:cpu={cpu}|mb={serial}|uuid={uuid}"
    )))
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn read_hardware_device_id() -> Option<String> {
    let board = std::fs::read_to_string("/sys/class/dmi/id/board_serial")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !is_placeholder_serial(s))
        .unwrap_or_default();
    let machine_id = std::fs::read_to_string("/etc/machine-id")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !is_placeholder_serial(s))
        .unwrap_or_default();
    if board.is_empty() && machine_id.is_empty() {
        return None;
    }
    Some(hash_device_seed_32(&format!(
        "feiyin:board={board}|mid={machine_id}"
    )))
}

fn read_device_id_backup(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    is_valid_device_id(trimmed).then(|| trimmed.to_string())
}

fn write_device_id_backup(path: &Path, id: &str) {
    if !is_valid_device_id(id) {
        return;
    }
    if read_device_id_backup(path).as_deref() == Some(id.trim()) {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = super::write_atomic(path, id.trim().as_bytes()) {
        log::warn!("write device_id backup failed ({path:?}): {e}");
    }
}

/// 解析/持久化设备 ID（可测纯依赖注入版本）：
/// 1) 保留既有合法 `existing`（防止已绑定终端升级后 `DeviceMismatch`），同时补写备份；
/// 2) 否则尝试读取系统用户目录备份；
/// 3) 否则基于 CPU+主板序列号生成 32 位 hex（硬件信息全不可用再回退随机 16 位 base32），并写入备份。
pub fn resolve_device_id_with(
    existing: &str,
    backup_path: Option<&Path>,
    hardware_fn: impl FnOnce() -> Option<String>,
) -> std::io::Result<String> {
    let existing = existing.trim();
    if is_valid_device_id(existing) {
        if let Some(bp) = backup_path {
            write_device_id_backup(bp, existing);
        }
        return Ok(existing.to_string());
    }
    if let Some(bp) = backup_path {
        if let Some(saved) = read_device_id_backup(bp) {
            return Ok(saved);
        }
    }
    let id = match hardware_fn().filter(|s| is_valid_device_id(s)) {
        Some(hw) => hw,
        None => base32(&random_bytes::<10>()?).to_lowercase(),
    };
    if let Some(bp) = backup_path {
        write_device_id_backup(bp, &id);
    }
    Ok(id)
}

#[derive(Debug)]
pub enum LocalUseError {
    NoLocal,
    InvalidUserId,
    Io(std::io::Error),
}

impl RemotePairing {
    pub fn path() -> PathBuf {
        super::data_dir().join("asr-remote.json")
    }

    pub fn load() -> Self {
        std::fs::read(Self::path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// 录音前取配对。FLASH-P3-B 起：配的是本机 flashasr ⇒ 按本机配对文件刷新地址 / key / 指纹
    ///（flashasr 重装 / 改端口后会变）。其余原样。
    pub fn load_for_use() -> Self {
        let mut cur = Self::load();
        if !cur.local {
            return cur;
        }
        match cur.refreshed_local(local_flashasr_pairing()) {
            Ok(Some(p)) => {
                if let Err(e) = p.save() {
                    log::warn!("FLASH-P3-B: save local flashasr pairing failed: {e}");
                }
                log::info!("FLASH-P3-B: refreshed local flashasr pairing ({})", p.lan);
                p
            }
            Ok(None) => {
                if cur.device_id.is_empty() {
                    if let Ok(adopted) = cur.clone().adopt_identity(&cur) {
                        cur = adopted;
                    }
                }
                cur
            }
            Err(e) => {
                log::warn!("FLASH-P3-B: adopt identity failed: {e}");
                cur
            }
        }
    }

    /// FLASH-P3-C：已确认连本机（`self.local`）时，按本机配对文件算出刷新后的配对；不用刷新 ⇒ `Ok(None)`。
    fn refreshed_local(&self, local: Option<Self>) -> std::io::Result<Option<Self>> {
        let Some(local) = local.filter(|_| self.local) else {
            return Ok(None);
        };
        if self.lan == local.lan && self.key == local.key && self.fingerprint == local.fingerprint {
            return Ok(None);
        }
        Ok(Some(local.adopt_identity(self)?.into_local()))
    }

    /// FLASH-P3-C + API.md §3.3/§3.4：用户确认连本机 flashasr，保存用户填写的 `user_id` 并记为本机。
    pub fn use_local_with_user_id(
        user_id: &str,
        device_name: Option<&str>,
    ) -> Result<Self, LocalUseError> {
        let uid = user_id.trim();
        if !is_valid_user_id(uid) {
            return Err(LocalUseError::InvalidUserId);
        }
        let Some(local) = local_flashasr_pairing() else {
            return Err(LocalUseError::NoLocal);
        };
        let old = Self::load();
        let mut p = local
            .adopt_identity(&old)
            .map_err(LocalUseError::Io)?
            .into_local();
        p.user_id = uid.to_string();
        if let Some(name) = device_name {
            p.device_name = name.trim().to_string();
        }
        p.bound = true;
        p.save().map_err(LocalUseError::Io)?;
        log::info!(
            "FLASH-P3-C: user confirmed local flashasr ({}, user_id={})",
            p.lan,
            p.user_id
        );
        Ok(p)
    }

    /// 标记为「本机 flashasr」：本机地址固定回环，只走内网，免配对码。
    fn into_local(mut self) -> Self {
        self.local = true;
        self.mode = NetMode::Lan;
        self.bound = true;
        self
    }

    pub fn save(&self) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        super::write_atomic(&Self::path(), &bytes)?;
        #[cfg(not(test))]
        if let Some(bp) = device_id_backup_path() {
            write_device_id_backup(&bp, &self.device_id);
        }
        Ok(())
    }

    /// 连接码 / 手动配对的基础连接信息是否齐全（含地址、key、指纹；尚未判 `user_id`）。
    pub fn has_endpoint_credentials(&self) -> bool {
        (!self.lan.is_empty() || !self.wan.is_empty())
            && !self.key.is_empty()
            && !self.fingerprint.is_empty()
    }

    /// 老版本升级迁移判定：已有连接凭据但缺合法 `user_id`（提示用户补充，避免直接发空串锁 IP）。
    pub fn has_legacy_credentials(&self) -> bool {
        self.has_endpoint_credentials() && !is_valid_user_id(&self.user_id)
    }

    /// 配齐了才能连：有地址、有 key、有指纹、且有合法 `user_id`。
    pub fn is_paired(&self) -> bool {
        self.has_endpoint_credentials() && is_valid_user_id(&self.user_id)
    }

    /// 解析连接码（二维码的文字版，API.md §3.1）。只填地址 / key / 指纹，模式与本机身份由调用方保留。
    pub fn from_pair_uri(code: &str) -> Result<Self, PairError> {
        let query = code
            .trim()
            .strip_prefix("flash-asr://pair?")
            .ok_or(PairError::BadCode)?;
        let mut p = Self::default();
        let mut version_ok = false;
        for kv in query.split('&') {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            let v = percent_decode(v);
            match k {
                "v" => version_ok = v == "1",
                "lan" => p.lan = v,
                "wan" => p.wan = v,
                "key" => p.key = v,
                "fp" => p.fingerprint = v,
                _ => {} // 以后加的字段：老版本忽略
            }
        }
        if !version_ok {
            return Err(PairError::BadCode);
        }
        let p = p.validated()?;
        if p.fingerprint.is_empty() {
            return Err(PairError::BadFingerprint);
        }
        Ok(p)
    }

    /// 手输：内网 / 外网地址至少一个，key 必填，指纹可空（空 = 第一次连接时让用户确认）。
    pub fn manual(lan: &str, wan: &str, key: &str, fingerprint: &str) -> Result<Self, PairError> {
        Self {
            lan: lan.to_string(),
            wan: wan.to_string(),
            key: key.to_string(),
            fingerprint: fingerprint.to_string(),
            ..Default::default()
        }
        .validated()
    }

    /// 指纹为空时保持为空（手输、待首次确认）；连接码必带指纹，由 `is_paired` / `has_endpoint_credentials` 兜住。
    fn validated(mut self) -> Result<Self, PairError> {
        self.lan = normalize_endpoint(&self.lan)?;
        self.wan = normalize_endpoint(&self.wan)?;
        if self.lan.is_empty() && self.wan.is_empty() {
            return Err(PairError::BadAddress);
        }
        self.key = normalize_key(&self.key);
        if self.key.is_empty() {
            return Err(PairError::MissingKey);
        }
        if !self.fingerprint.trim().is_empty() {
            self.fingerprint = normalize_fingerprint(&self.fingerprint)?;
        }
        Ok(self)
    }

    /// 新配对信息继承本机设备代码 / 名称 / 内外网模式 / 既有 user_id（若新版未指定）。
    pub fn adopt_identity(mut self, old: &Self) -> std::io::Result<Self> {
        let backup = if cfg!(test) {
            None
        } else {
            device_id_backup_path()
        };
        self.device_id = resolve_device_id_with(
            &old.device_id,
            backup.as_deref(),
            hardware_device_id,
        )?;
        self.device_name = old.device_name.clone();
        self.mode = old.mode;
        if self.user_id.is_empty() && is_valid_user_id(&old.user_id) {
            self.user_id = old.user_id.clone();
        }
        Ok(self)
    }

    /// 按模式排好的待试地址：`(主机:端口, "lan" | "wan")`。自动 = 内网在前。
    pub fn candidates(&self) -> Vec<(&str, &'static str)> {
        let lan = (!self.lan.is_empty()).then_some((self.lan.as_str(), "lan"));
        let wan = (!self.wan.is_empty()).then_some((self.wan.as_str(), "wan"));
        match self.mode {
            NetMode::Auto => [lan, wan].into_iter().flatten().collect(),
            NetMode::Lan => lan.into_iter().collect(),
            NetMode::Wan => wan.into_iter().collect(),
        }
    }

    /// 发给服务端的终端名称：用户填的，没填取计算机名。
    pub fn effective_device_name(&self) -> String {
        let n = self.device_name.trim();
        if n.is_empty() {
            computer_name()
        } else {
            n.to_string()
        }
    }
}

/// 计算机名（取不到 ⇒ "Feiyin"）。进程内只取一次（macOS 要起 `scutil` 子进程）。
pub fn computer_name() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(read_computer_name).clone()
}

fn read_computer_name() -> String {
    #[cfg(target_os = "windows")]
    let name = std::env::var("COMPUTERNAME").ok();
    #[cfg(target_os = "macos")]
    let name = std::process::Command::new("scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let name = std::env::var("HOSTNAME").ok();
    name.map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Feiyin".to_string())
}

/// FLASH-P3-B：本机 flashasr 写的本机配对文件（API.md §3.4）：`<用户配置目录>/flashasr/local-pairing.json`。
pub fn local_flashasr_pairing_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("flashasr").join("local-pairing.json"))
}

/// FLASH-P3-B：读本机 flashasr 的配对（没装 / 没运行过 / 文件坏 ⇒ `None`）。只有地址 / key / 指纹。
pub fn local_flashasr_pairing() -> Option<RemotePairing> {
    let bytes = std::fs::read(local_flashasr_pairing_path()?).ok()?;
    parse_local_pairing(&bytes)
}

fn parse_local_pairing(bytes: &[u8]) -> Option<RemotePairing> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    RemotePairing::from_pair_uri(v.get("uri")?.as_str()?).ok()
}

/// FLASH-P3-C：「连接能不能用」（首次连接向导弹不弹的判据；由现状推导，不新增配置项）。
pub fn connection_ready(asr_model: &str, asr_api_key: &str, remote_paired: bool) -> bool {
    match asr_model {
        "fun_asr_realtime" => !asr_api_key.trim().is_empty(),
        "feiyin_server" => remote_paired,
        _ => false,
    }
}

/// FLASH-P3-C：按当前文件现判 [`connection_ready`]（只在连 flashasr 时才读配对文件）。
pub fn connection_ready_now(asr_model: &str, asr_api_key: &str) -> bool {
    connection_ready(
        asr_model,
        asr_api_key,
        asr_model == "feiyin_server" && RemotePairing::load().is_paired(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: &str = "ab01ab01ab01ab01ab01ab01ab01ab01ab01ab01ab01ab01ab01ab01ab01ab01";

    #[test]
    fn user_id_and_pair_code_validation() {
        for good in ["a", "Gavin01", "A12345678901", "User9"] {
            assert!(is_valid_user_id(good), "expected valid user_id: {good}");
        }
        for bad in ["", "1abc", "Gavin-01", "Gavin_01", "用户01", "Abcdefghijklm", "a b"] {
            assert!(!is_valid_user_id(bad), "expected invalid user_id: {bad}");
        }
        for good in ["000000", "482910", " 999999 "] {
            assert!(is_valid_pair_code(good), "expected valid pair_code: {good}");
        }
        for bad in ["", "12345", "1234567", "12345a", "abcdef"] {
            assert!(!is_valid_pair_code(bad), "expected invalid pair_code: {bad}");
        }
        assert!(is_valid_device_id(&"a".repeat(32)));
        assert!(!is_valid_device_id(&"a".repeat(33)));
        assert!(!is_valid_device_id("bad id"));
    }

    #[test]
    fn device_id_backup_and_hardware_resolution() {
        let dir = std::env::temp_dir().join(format!(
            "feiyin-devid-test-{}-{}",
            std::process::id(),
            super::super::now_ts()
        ));
        let backup = dir.join("device-id");
        let _ = std::fs::remove_dir_all(&dir);

        // 1. 全新生成（硬件回调提供 32 位 hex）⇒ 返回硬件 ID 并写入备份
        let id = resolve_device_id_with("", Some(&backup), || Some("deadbeef".repeat(4))).unwrap();
        assert_eq!(id, "deadbeef".repeat(4));
        assert!(is_valid_device_id(&id));
        assert_eq!(read_device_id_backup(&backup).as_deref(), Some(id.as_str()));

        // 2. 重装后本地 existing 为空，备份还在 ⇒ 从备份恢复（不再换号）
        let restored = resolve_device_id_with("", Some(&backup), || Some("other".repeat(4))).unwrap();
        assert_eq!(restored, id);

        // 3. 存量老配置已有 16 位合法 existing ⇒ 原样保留（不触发 DeviceMismatch）并覆盖同步备份
        let legacy = "abc1234567890def";
        let kept = resolve_device_id_with(legacy, Some(&backup), || Some("new".repeat(8))).unwrap();
        assert_eq!(kept, legacy);
        assert_eq!(read_device_id_backup(&backup).as_deref(), Some(legacy));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_uri_round_trip_with_server_format() {
        let uri = super::super::pairing::pair_uri(
            "192.168.1.5:7860",
            Some("asr.example.com:17860"),
            "ABCD-efgh",
            FP,
        );
        let mut p = RemotePairing::from_pair_uri(&format!("  {uri}\n")).unwrap();
        assert_eq!(p.lan, "192.168.1.5:7860");
        assert_eq!(p.wan, "asr.example.com:17860");
        assert_eq!(p.key, "ABCDEFGH");
        assert_eq!(p.fingerprint, FP);
        assert!(p.has_endpoint_credentials());
        assert!(!p.is_paired(), "缺 user_id 时未完整配对");
        assert!(p.has_legacy_credentials());
        p.user_id = "Gavin01".into();
        assert!(p.is_paired());
        assert!(!p.has_legacy_credentials());
    }

    #[test]
    fn pair_uri_rejects_bad_input() {
        assert_eq!(
            RemotePairing::from_pair_uri("http://x?v=1"),
            Err(PairError::BadCode)
        );
        assert_eq!(
            RemotePairing::from_pair_uri("flash-asr://pair?v=2&lan=a:1&key=K&fp=00"),
            Err(PairError::BadCode),
            "不认识的版本"
        );
        assert_eq!(
            RemotePairing::from_pair_uri(&format!("flash-asr://pair?v=1&key=K&fp={FP}")),
            Err(PairError::BadAddress)
        );
        assert_eq!(
            RemotePairing::from_pair_uri(&format!("flash-asr://pair?v=1&lan=a&fp={FP}")),
            Err(PairError::MissingKey)
        );
        assert_eq!(
            RemotePairing::from_pair_uri("flash-asr://pair?v=1&lan=a&key=K&fp=12"),
            Err(PairError::BadFingerprint)
        );
    }

    #[test]
    fn endpoint_normalization() {
        assert_eq!(normalize_endpoint(" 10.0.0.2 ").unwrap(), "10.0.0.2:7860");
        assert_eq!(normalize_endpoint("a.com:443").unwrap(), "a.com:443");
        assert_eq!(normalize_endpoint("[fe80::1]").unwrap(), "[fe80::1]:7860");
        assert_eq!(normalize_endpoint("[::1]:9").unwrap(), "[::1]:9");
        assert_eq!(normalize_endpoint("").unwrap(), "");
        for bad in [
            "fe80::1", "a.com:0", "a.com:x", "a b", "a.com/x", "[::1]x", ":80",
        ] {
            assert_eq!(normalize_endpoint(bad), Err(PairError::BadAddress), "{bad}");
        }
    }

    #[test]
    fn manual_entry_fingerprint_optional() {
        let p = RemotePairing::manual("", "a.com", "k-1", "").unwrap();
        assert_eq!(p.wan, "a.com:7860");
        assert_eq!(p.key, "K1");
        assert!(p.fingerprint.is_empty());
        assert!(!p.is_paired(), "没确认指纹不能连");
        let mut p = RemotePairing::manual("10.0.0.2", "", "k", &FP.to_uppercase()).unwrap();
        assert_eq!(p.fingerprint, FP);
        p.user_id = "Demo01".into();
        assert!(p.is_paired());
        assert_eq!(
            RemotePairing::manual("", "", "k", ""),
            Err(PairError::BadAddress)
        );
    }

    #[test]
    fn identity_kept_across_repairing_and_candidates_order() {
        let fresh = RemotePairing::manual("10.0.0.2", "a.com", "k", FP).unwrap();
        let first = fresh
            .clone()
            .adopt_identity(&RemotePairing::default())
            .unwrap();
        assert!(is_valid_device_id(&first.device_id));
        let mut old = first.clone();
        old.mode = NetMode::Wan;
        old.device_name = "书房".into();
        old.user_id = "Gavin01".into();
        let again = fresh.adopt_identity(&old).unwrap();
        assert_eq!(again.device_id, first.device_id, "重新配对沿用设备代码");
        assert_eq!(again.device_name, "书房");
        assert_eq!(again.user_id, "Gavin01");
        assert_eq!(again.candidates(), vec![("a.com:7860", "wan")]);
        let mut auto = again;
        auto.mode = NetMode::Auto;
        assert_eq!(
            auto.candidates(),
            vec![("10.0.0.2:7860", "lan"), ("a.com:7860", "wan")]
        );
    }

    /// FLASH-P3-C：连接可用判定（向导弹不弹）。
    #[test]
    fn connection_ready_rules() {
        assert!(connection_ready("fun_asr_realtime", "sk-1", false));
        assert!(!connection_ready("fun_asr_realtime", "  ", true));
        assert!(connection_ready("feiyin_server", "", true));
        assert!(!connection_ready("feiyin_server", "sk-1", false));
        assert!(!connection_ready("performance", "sk-1", true));
    }

    #[test]
    fn into_local_marks_local_lan() {
        let p = RemotePairing::manual("127.0.0.1:7861", "", "k", FP)
            .unwrap()
            .into_local();
        assert!(p.local);
        assert!(p.bound);
        assert_eq!(p.mode, NetMode::Lan);
    }

    /// FLASH-P3-C：录音前刷新只对「用户已确认的本机」生效。
    #[test]
    fn refreshed_local_only_for_confirmed_local() {
        let local_file = RemotePairing::manual("127.0.0.1:7861", "", "NEWKEY", FP).unwrap();
        let none = RemotePairing::default();
        assert_eq!(
            none.refreshed_local(Some(local_file.clone())).unwrap(),
            None
        );
        let remote = RemotePairing::manual("10.0.0.2", "", "k", FP).unwrap();
        assert_eq!(
            remote.refreshed_local(Some(local_file.clone())).unwrap(),
            None
        );
        let mut confirmed = local_file
            .clone()
            .adopt_identity(&RemotePairing::default())
            .unwrap()
            .into_local();
        confirmed.user_id = "Gavin01".into();
        assert_eq!(
            confirmed.refreshed_local(Some(local_file.clone())).unwrap(),
            None
        );
        assert_eq!(confirmed.refreshed_local(None).unwrap(), None);
        confirmed.device_name = "书房".into();
        let moved = RemotePairing::manual("127.0.0.1:7999", "", "OTHER", FP).unwrap();
        let p = confirmed.refreshed_local(Some(moved)).unwrap().unwrap();
        assert_eq!(p.lan, "127.0.0.1:7999");
        assert_eq!(p.key, "OTHER");
        assert_eq!(p.device_id, confirmed.device_id);
        assert_eq!(p.device_name, "书房");
        assert_eq!(p.user_id, "Gavin01");
        assert!(p.local);
        assert_eq!(p.mode, NetMode::Lan);
    }

    /// FLASH-P3-B：本机配对文件按连接码解析；坏文件 ⇒ None。
    #[test]
    fn local_pairing_file_parsed_as_pair_uri() {
        let fp = "a".repeat(64);
        let json = format!(
            r#"{{"terminal_id":"t1","uri":"flash-asr://pair?v=1&lan=127.0.0.1:7861&key=ABCD-EFGH&fp={fp}","port":7861}}"#
        );
        let mut p = parse_local_pairing(json.as_bytes()).expect("应能解析");
        assert_eq!(p.lan, "127.0.0.1:7861");
        assert_eq!(p.key, "ABCDEFGH");
        assert!(p.has_endpoint_credentials());
        assert!(!p.is_paired());
        p.user_id = "Gavin01".into();
        assert!(p.is_paired());
        assert!(parse_local_pairing(b"{}").is_none());
        assert!(parse_local_pairing(b"garbage").is_none());
        assert!(
            parse_local_pairing(
                format!(r#"{{"uri":"feiyin-asr://pair?v=1&lan=a:1&key=K&fp={fp}"}}"#).as_bytes()
            )
            .is_none(),
            "旧前缀不认"
        );
    }
}
