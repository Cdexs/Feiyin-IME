//! API.md §5.6.1：基于已验证 TLS 1.3 指纹连接的轻量 WebSocket JSON RPC 客户端。
//!
//! 用于 `pair-terminal`、`get-wordbook`、`update-wordbook`，仅依赖 `std + serde + serde_json + ring + rustls`，
//! 同时供主程序（`feiyin-ime`）与配置界面（`src-tauri`）共用。

use std::fmt;
use std::io::{self, Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::digest;
use serde::Deserialize;

use super::pairing::random_bytes;
use super::remote::{
    is_valid_device_id, is_valid_pair_code, is_valid_user_id, NetMode, RemotePairing,
};
use super::tls_pin::{
    self, fetch_status, race_tcp, tls_connect, tls_wrap, PinnedCert, StatusCheck, TlsStream,
    SUPPORTED_PROTOCOL,
};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_MESSAGE: usize = 1024 * 1024; // API.md §4.4: 1 MiB

const OP_CONT: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BIN: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalPairedResult {
    pub terminal_id: String,
    pub user_id: String,
    pub device_id: String,
    pub device_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RemoteWordbookEntry {
    pub word: String,
    pub source: String,
    pub hit_count: i64,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

impl Default for RemoteWordbookEntry {
    fn default() -> Self {
        Self {
            word: String::new(),
            source: "user".to_string(),
            hit_count: 0,
            created_at: String::new(),
            last_used_at: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WordbookSyncResult {
    pub user_id: String,
    pub user_count: usize,
    pub system_count: usize,
    pub user_words: Vec<String>,
    pub system_words: Vec<String>,
    pub entries: Vec<RemoteWordbookEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsRpcError {
    NotPaired,
    InvalidUserId,
    InvalidPairCode,
    MissingDeviceInfo,
    FingerprintMismatch,
    ProtocolMismatch(u32),
    Rejected(u16, String),
    TaskFailed(String, String),
    Unreachable(String),
    Protocol(String),
}

impl WsRpcError {
    /// 映射到设置界面 (`errorText`) 与主程序错误识别的标准错误码。
    pub fn ui_code(&self) -> String {
        match self {
            Self::NotPaired => "not_paired".to_string(),
            Self::InvalidUserId => "InvalidUserId".to_string(),
            Self::InvalidPairCode => "InvalidPairCode".to_string(),
            Self::MissingDeviceInfo => "MissingDeviceInfo".to_string(),
            Self::FingerprintMismatch => "fingerprint_mismatch".to_string(),
            Self::ProtocolMismatch(_) => "protocol_mismatch".to_string(),
            Self::Rejected(_, code) if !code.is_empty() => code.clone(),
            Self::Rejected(503, _) => "ServicePaused".to_string(),
            Self::Rejected(401, _) => "InvalidKey".to_string(),
            Self::Rejected(_, _) => "unreachable".to_string(),
            Self::TaskFailed(code, _) if !code.is_empty() => code.clone(),
            Self::TaskFailed(_, _) => "InternalError".to_string(),
            Self::Unreachable(_) => "unreachable".to_string(),
            Self::Protocol(_) => "InternalError".to_string(),
        }
    }
}

impl fmt::Display for WsRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPaired => write!(f, "服务端错误：NotPaired"),
            Self::InvalidUserId => write!(f, "服务端错误：InvalidUserId"),
            Self::InvalidPairCode => write!(f, "服务端错误：InvalidPairCode"),
            Self::MissingDeviceInfo => write!(f, "服务端错误：MissingDeviceInfo"),
            Self::FingerprintMismatch => write!(f, "服务端错误：FingerprintMismatch"),
            Self::ProtocolMismatch(v) => write!(f, "服务端错误：ProtocolMismatch (protocol={v})"),
            Self::Rejected(status, code) => {
                if code.is_empty() {
                    write!(f, "服务端错误：HTTP {status}")
                } else {
                    write!(f, "服务端错误：{code} (HTTP {status})")
                }
            }
            Self::TaskFailed(code, msg) => {
                if msg.is_empty() {
                    write!(f, "服务端错误：{code}")
                } else {
                    write!(f, "服务端错误：{code}: {msg}")
                }
            }
            Self::Unreachable(e) => write!(f, "网络失败：{e}"),
            Self::Protocol(e) => write!(f, "协议错误：{e}"),
        }
    }
}

impl std::error::Error for WsRpcError {}

fn next_task_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let rnd = random_bytes::<4>().unwrap_or([0x12, 0x34, 0x56, 0x78]);
    format!(
        "{prefix}-{:08x}{:02x}{:02x}{:02x}{:02x}",
        (nanos & 0xffff_ffff) as u32,
        rnd[0],
        rnd[1],
        rnd[2],
        rnd[3]
    )
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn ws_accept_key(client_key: &str) -> String {
    let combined = format!("{client_key}{WS_GUID}");
    let hash = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, combined.as_bytes());
    base64_encode(hash.as_ref())
}

fn feiyin_identity_json(p: &RemotePairing, pair_code: Option<&str>) -> serde_json::Value {
    let mut v = serde_json::json!({
        "user_id": p.user_id.trim(),
        "device_id": p.device_id.trim(),
        "device_name": p.effective_device_name(),
    });
    if let Some(code) = pair_code {
        let c = code.trim();
        if !c.is_empty() {
            v["pair_code"] = serde_json::json!(c);
        }
    }
    v
}

pub fn build_pair_terminal_msg(
    task_id: &str,
    p: &RemotePairing,
    pair_code: &str,
) -> serde_json::Value {
    serde_json::json!({
        "header": {
            "action": "pair-terminal",
            "task_id": task_id,
        },
        "payload": {
            "feiyin": feiyin_identity_json(p, Some(pair_code)),
        }
    })
}

pub fn build_get_wordbook_msg(task_id: &str, p: &RemotePairing) -> serde_json::Value {
    serde_json::json!({
        "header": {
            "action": "get-wordbook",
            "task_id": task_id,
        },
        "payload": {
            "feiyin": feiyin_identity_json(p, None),
        }
    })
}

/// API.md §5.6.1 (2)：只能发送全量 `user_words`，绝不携带 `system_words`。
pub fn build_update_wordbook_msg(
    task_id: &str,
    p: &RemotePairing,
    user_words: &[String],
) -> serde_json::Value {
    serde_json::json!({
        "header": {
            "action": "update-wordbook",
            "task_id": task_id,
        },
        "payload": {
            "feiyin": feiyin_identity_json(p, None),
            "user_words": user_words,
        }
    })
}

fn encode_frame(opcode: u8, payload: &[u8], mask_key: Option<[u8; 4]>) -> Vec<u8> {
    let n = payload.len();
    let mut head = Vec::with_capacity(14 + n);
    head.push(0x80 | opcode);
    let mbit = if mask_key.is_some() { 0x80 } else { 0x00 };
    if n < 126 {
        head.push(mbit | (n as u8));
    } else if n < 65536 {
        head.push(mbit | 126);
        head.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        head.push(mbit | 127);
        head.extend_from_slice(&(n as u64).to_be_bytes());
    }
    if let Some(key) = mask_key {
        head.extend_from_slice(&key);
        for (i, &b) in payload.iter().enumerate() {
            head.push(b ^ key[i % 4]);
        }
    } else {
        head.extend_from_slice(payload);
    }
    head
}

struct WsStream<S: Read + Write> {
    stream: S,
    buf: Vec<u8>,
}

impl<S: Read + Write> WsStream<S> {
    fn new(stream: S, leftover: Vec<u8>) -> Self {
        Self {
            stream,
            buf: leftover,
        }
    }

    fn read_exact_buffered(&mut self, n: usize) -> io::Result<Vec<u8>> {
        while self.buf.len() < n {
            let mut chunk = [0u8; 4096];
            let got = self.stream.read(&mut chunk)?;
            if got == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "websocket connection closed",
                ));
            }
            self.buf.extend_from_slice(&chunk[..got]);
        }
        let out: Vec<u8> = self.buf.drain(..n).collect();
        Ok(out)
    }

    fn read_frame(&mut self) -> io::Result<(bool, u8, Vec<u8>)> {
        let head = self.read_exact_buffered(2)?;
        let b0 = head[0];
        let b1 = head[1];
        let fin = (b0 & 0x80) != 0;
        if (b0 & 0x70) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "reserved bits set in websocket frame",
            ));
        }
        let opcode = b0 & 0x0F;
        let masked = (b1 & 0x80) != 0;
        let mut len = (b1 & 0x7F) as usize;
        if len == 126 {
            let ext = self.read_exact_buffered(2)?;
            len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
        } else if len == 127 {
            let ext = self.read_exact_buffered(8)?;
            let raw_len = u64::from_be_bytes(ext.try_into().unwrap());
            if raw_len > MAX_MESSAGE as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "websocket frame exceeds 1 MiB limit",
                ));
            }
            len = raw_len as usize;
        }
        if opcode >= 0x8 && (!fin || len > 125) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid websocket control frame",
            ));
        }
        let mask_key = if masked {
            let m = self.read_exact_buffered(4)?;
            Some([m[0], m[1], m[2], m[3]])
        } else {
            None
        };
        let mut payload = if len > 0 {
            self.read_exact_buffered(len)?
        } else {
            Vec::new()
        };
        if let Some(mask) = mask_key {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        Ok((fin, opcode, payload))
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mask = random_bytes::<4>()?;
        let frame = encode_frame(opcode, payload, Some(mask));
        self.stream.write_all(&frame)?;
        self.stream.flush()
    }

    fn send_json(&mut self, v: &serde_json::Value) -> Result<(), WsRpcError> {
        let s = serde_json::to_string(v).map_err(|e| WsRpcError::Protocol(e.to_string()))?;
        self.send_frame(OP_TEXT, s.as_bytes())
            .map_err(|e| WsRpcError::Unreachable(e.to_string()))
    }

    fn recv_text(&mut self) -> Result<String, WsRpcError> {
        let mut msg_op: Option<u8> = None;
        let mut acc: Vec<u8> = Vec::new();
        loop {
            let (fin, op, payload) = self
                .read_frame()
                .map_err(|e| WsRpcError::Unreachable(e.to_string()))?;
            match op {
                OP_PING => {
                    let _ = self.send_frame(OP_PONG, &payload);
                    continue;
                }
                OP_PONG => continue,
                OP_CLOSE => {
                    let _ = self.send_frame(OP_CLOSE, &payload[..payload.len().min(2)]);
                    return Err(WsRpcError::Unreachable("server closed connection".into()));
                }
                OP_TEXT | OP_BIN => {
                    if msg_op.is_some() {
                        return Err(WsRpcError::Protocol("overlapping websocket frames".into()));
                    }
                    msg_op = Some(op);
                    acc.extend_from_slice(&payload);
                }
                OP_CONT => {
                    if msg_op.is_none() {
                        return Err(WsRpcError::Protocol(
                            "continuation frame without start".into(),
                        ));
                    }
                    if acc.len() + payload.len() > MAX_MESSAGE {
                        return Err(WsRpcError::Protocol("message exceeds 1 MiB".into()));
                    }
                    acc.extend_from_slice(&payload);
                }
                other => {
                    return Err(WsRpcError::Protocol(format!(
                        "unexpected opcode {other:#x}"
                    )));
                }
            }
            if fin {
                let final_op = msg_op.take().unwrap_or(OP_TEXT);
                if final_op == OP_BIN {
                    acc.clear();
                    continue;
                }
                return String::from_utf8(acc).map_err(|e| WsRpcError::Protocol(e.to_string()));
            }
        }
    }

    fn close_gracefully(&mut self) {
        let _ = self.send_frame(OP_CLOSE, &1000u16.to_be_bytes());
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn parse_http_head(head: &[u8]) -> Option<(u16, Option<usize>, Option<String>, Option<String>)> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let status_line = lines.next()?;
    let status = status_line.split_whitespace().nth(1)?.parse::<u16>().ok()?;
    let mut content_len = None;
    let mut upgrade = None;
    let mut accept = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            } else if k.trim().eq_ignore_ascii_case("upgrade") {
                upgrade = Some(v.trim().to_string());
            } else if k.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                accept = Some(v.trim().to_string());
            }
        }
    }
    Some((status, content_len, upgrade, accept))
}

fn upgrade_tls_to_ws(
    mut tls: TlsStream,
    endpoint: &str,
    key: &str,
) -> Result<WsStream<TlsStream>, WsRpcError> {
    let raw_key = random_bytes::<16>().map_err(|e| WsRpcError::Protocol(e.to_string()))?;
    let ws_key = base64_encode(&raw_key);
    let req = format!(
        "GET / HTTP/1.1\r\nHost: {endpoint}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n\
         Authorization: Bearer {key}\r\n\r\n"
    );
    tls.write_all(req.as_bytes())
        .and_then(|_| tls.flush())
        .map_err(|e| WsRpcError::Unreachable(e.to_string()))?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let head_end;
    loop {
        match tls.read(&mut chunk) {
            Ok(0) => {
                return Err(WsRpcError::Unreachable(
                    "connection closed during upgrade".into(),
                ));
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => return Err(WsRpcError::Unreachable(e.to_string())),
        }
        if let Some(end) = find_header_end(&buf) {
            head_end = end;
            break;
        }
        if buf.len() > 32 * 1024 {
            return Err(WsRpcError::Protocol("HTTP upgrade header too large".into()));
        }
    }

    let (status, content_len, upgrade, accept) = parse_http_head(&buf[..head_end])
        .ok_or_else(|| WsRpcError::Protocol("invalid HTTP upgrade response".into()))?;

    if status != 101 {
        let mut body = buf[head_end..].to_vec();
        if let Some(want) = content_len {
            while body.len() < want {
                match tls.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => body.extend_from_slice(&chunk[..n]),
                }
            }
            body.truncate(want);
        } else {
            while body.len() < 4096 {
                match tls.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => body.extend_from_slice(&chunk[..n]),
                }
            }
        }
        let code = String::from_utf8_lossy(&body).trim().to_string();
        return Err(WsRpcError::Rejected(status, code));
    }

    if !upgrade
        .as_deref()
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
    {
        return Err(WsRpcError::Protocol("missing Upgrade: websocket".into()));
    }
    if accept.as_deref() != Some(ws_accept_key(&ws_key).as_str()) {
        return Err(WsRpcError::Protocol("Sec-WebSocket-Accept mismatch".into()));
    }

    let leftover = buf[head_end..].to_vec();
    Ok(WsStream::new(tls, leftover))
}

fn check_protocol_on_endpoint(
    endpoint: &str,
    p: &RemotePairing,
    timeout: Duration,
) -> Result<(), WsRpcError> {
    match fetch_status(endpoint, &p.fingerprint, &p.key, timeout) {
        Ok(StatusCheck::Ok(st)) => {
            if let Some(proto) = st.protocol {
                if proto != SUPPORTED_PROTOCOL {
                    return Err(WsRpcError::ProtocolMismatch(proto));
                }
            }
            Ok(())
        }
        Ok(StatusCheck::FingerprintMismatch) => Err(WsRpcError::FingerprintMismatch),
        Ok(StatusCheck::Rejected(status, code)) => Err(WsRpcError::Rejected(status, code)),
        Err(e) => Err(WsRpcError::Unreachable(e.to_string())),
    }
}

fn pick_and_connect(
    p: &RemotePairing,
    timeout: Duration,
    verify_status_protocol: bool,
) -> Result<(WsStream<TlsStream>, String), WsRpcError> {
    let candidates = p.candidates();
    if candidates.is_empty() {
        return Err(WsRpcError::NotPaired);
    }

    let open_endpoint = |tls: TlsStream, ep: &str| -> Result<WsStream<TlsStream>, WsRpcError> {
        upgrade_tls_to_ws(tls, ep, &p.key)
    };

    if matches!(p.mode, NetMode::Auto) && candidates.len() >= 2 {
        match race_tcp(&candidates, timeout) {
            Ok((tcp, ep, _)) => {
                if verify_status_protocol {
                    check_protocol_on_endpoint(&ep, p, timeout)?;
                }
                let verifier = PinnedCert::new(Some(&p.fingerprint));
                let tls = match tls_wrap(tcp, &ep, &verifier, timeout) {
                    Ok(s) => s,
                    Err(_) if verifier.mismatched() => return Err(WsRpcError::FingerprintMismatch),
                    Err(e) => return Err(WsRpcError::Unreachable(e.to_string())),
                };
                let ws = open_endpoint(tls, &ep)?;
                return Ok((ws, ep));
            }
            Err(e) => return Err(WsRpcError::Unreachable(e.to_string())),
        }
    }

    let mut last_net_err = None;
    for (ep, _) in candidates {
        if verify_status_protocol {
            match check_protocol_on_endpoint(ep, p, timeout) {
                Ok(()) => {}
                Err(WsRpcError::Unreachable(e)) => {
                    last_net_err = Some(e);
                    continue;
                }
                Err(fatal) => return Err(fatal),
            }
        }
        let verifier = PinnedCert::new(Some(&p.fingerprint));
        let tls = match tls_connect(ep, &verifier, timeout) {
            Ok(s) => s,
            Err(_) if verifier.mismatched() => return Err(WsRpcError::FingerprintMismatch),
            Err(e) => {
                last_net_err = Some(e.to_string());
                continue;
            }
        };
        let ws = open_endpoint(tls, ep)?;
        return Ok((ws, ep.to_string()));
    }

    Err(WsRpcError::Unreachable(
        last_net_err.unwrap_or_else(|| "unreachable".to_string()),
    ))
}

fn validate_identity_for_rpc(p: &RemotePairing) -> Result<(), WsRpcError> {
    if !p.has_endpoint_credentials() {
        return Err(WsRpcError::NotPaired);
    }
    if !is_valid_user_id(p.user_id.trim()) {
        return Err(WsRpcError::InvalidUserId);
    }
    if !is_valid_device_id(p.device_id.trim()) || p.effective_device_name().trim().is_empty() {
        return Err(WsRpcError::MissingDeviceInfo);
    }
    Ok(())
}

fn parse_wordbook_payload(payload: &serde_json::Value) -> WordbookSyncResult {
    let user_id = payload
        .get("user_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let user_words: Vec<String> = payload
        .get("user_words")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let system_words: Vec<String> = payload
        .get("system_words")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let user_count = payload
        .get("user_count")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(user_words.len());
    let system_count = payload
        .get("system_count")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(system_words.len());
    let entries: Vec<RemoteWordbookEntry> = payload
        .get("entries")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| serde_json::from_value::<RemoteWordbookEntry>(item.clone()).ok())
                .filter(|e| !e.word.trim().is_empty())
                .collect()
        })
        .unwrap_or_default();

    WordbookSyncResult {
        user_id,
        user_count,
        system_count,
        user_words,
        system_words,
        entries,
    }
}

fn await_event_for_task(
    ws: &mut WsStream<TlsStream>,
    task_id: &str,
    expected_event: &str,
) -> Result<serde_json::Value, WsRpcError> {
    loop {
        let raw = ws.recv_text()?;
        let val: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| WsRpcError::Protocol(format!("bad json event: {e}")))?;
        let header = &val["header"];
        let ev_task_id = header.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
        if !ev_task_id.is_empty() && ev_task_id != task_id {
            continue;
        }
        let event = header.get("event").and_then(|v| v.as_str()).unwrap_or("");
        if event == "task-failed" {
            let code = header
                .get("error_code")
                .and_then(|v| v.as_str())
                .unwrap_or("InternalError")
                .to_string();
            let msg = header
                .get("error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            return Err(WsRpcError::TaskFailed(code, msg));
        }
        if event == expected_event {
            return Ok(val);
        }
        // API.md §11.2：忽略不认识的事件。
    }
}

/// 已升级并鉴权过的长寿命 RPC 会话，可在同一连接依次发 `get-wordbook` 与 `update-wordbook`。
pub struct WsRpcSession {
    ws: WsStream<TlsStream>,
}

impl WsRpcSession {
    pub fn connect(p: &RemotePairing, timeout: Duration) -> Result<Self, WsRpcError> {
        validate_identity_for_rpc(p)?;
        let (ws, _) = pick_and_connect(p, timeout, false)?;
        Ok(Self { ws })
    }

    pub fn get_wordbook(&mut self, p: &RemotePairing) -> Result<WordbookSyncResult, WsRpcError> {
        validate_identity_for_rpc(p)?;
        let tid = next_task_id("wb-get");
        let msg = build_get_wordbook_msg(&tid, p);
        self.ws.send_json(&msg)?;
        let ev = await_event_for_task(&mut self.ws, &tid, "wordbook-result")?;
        Ok(parse_wordbook_payload(&ev["payload"]))
    }

    pub fn update_wordbook(
        &mut self,
        p: &RemotePairing,
        user_words: &[String],
    ) -> Result<WordbookSyncResult, WsRpcError> {
        validate_identity_for_rpc(p)?;
        let tid = next_task_id("wb-upd");
        let msg = build_update_wordbook_msg(&tid, p, user_words);
        self.ws.send_json(&msg)?;
        let ev = await_event_for_task(&mut self.ws, &tid, "wordbook-updated")?;
        Ok(parse_wordbook_payload(&ev["payload"]))
    }

    pub fn close(mut self) {
        self.ws.close_gracefully();
    }
}

/// API.md §5.6.1 (1)：配对时立即校验 6 位数字配对码并绑定 `(user_id, device_id, device_name)`。
/// 也会同时校验 `/v1/status` 的 `protocol` 版本兼容性。
pub fn pair_terminal(
    p: &RemotePairing,
    pair_code: &str,
    timeout: Duration,
) -> Result<TerminalPairedResult, WsRpcError> {
    validate_identity_for_rpc(p)?;
    if !is_valid_pair_code(pair_code) {
        return Err(WsRpcError::InvalidPairCode);
    }
    let (mut ws, _) = pick_and_connect(p, timeout, true)?;
    let tid = next_task_id("pair");
    let msg = build_pair_terminal_msg(&tid, p, pair_code);
    ws.send_json(&msg)?;
    let ev = await_event_for_task(&mut ws, &tid, "terminal-paired")?;
    ws.close_gracefully();
    let payload = &ev["payload"];
    Ok(TerminalPairedResult {
        terminal_id: payload
            .get("terminal_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        user_id: payload
            .get("user_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&p.user_id)
            .to_string(),
        device_id: payload
            .get("device_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&p.device_id)
            .to_string(),
        device_name: payload
            .get("device_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

#[allow(dead_code)]
pub fn get_wordbook(p: &RemotePairing, timeout: Duration) -> Result<WordbookSyncResult, WsRpcError> {
    let mut sess = WsRpcSession::connect(p, timeout)?;
    let res = sess.get_wordbook(p);
    sess.close();
    res
}

#[allow(dead_code)]
pub fn update_wordbook(
    p: &RemotePairing,
    user_words: &[String],
    timeout: Duration,
) -> Result<WordbookSyncResult, WsRpcError> {
    let mut sess = WsRpcSession::connect(p, timeout)?;
    let res = sess.update_wordbook(p, user_words);
    sess.close();
    res
}

/// 同一 WebSocket 会话内完成「拉取云端 → 3-way 合并 → 必要时上传 → 回写本地缓存」。
#[allow(dead_code)]
pub fn run_wordbook_sync(
    p: &RemotePairing,
    timeout: Duration,
    load_local_user: impl FnOnce() -> Result<Vec<String>, String>,
    load_baseline: impl FnOnce(&str) -> Result<Option<Vec<String>>, String>,
    merge_fn: impl FnOnce(&[String], &[String], Option<&[String]>) -> Vec<String>,
    apply_fn: impl FnOnce(&str, &[String], &[String], &[RemoteWordbookEntry]) -> Result<(), String>,
) -> Result<WordbookSyncResult, WsRpcError> {
    validate_identity_for_rpc(p)?;
    let uid = p.user_id.trim();
    let local_user = load_local_user().map_err(WsRpcError::Protocol)?;
    let baseline = load_baseline(uid).map_err(WsRpcError::Protocol)?;

    let mut sess = WsRpcSession::connect(p, timeout)?;
    let remote = match sess.get_wordbook(p) {
        Ok(r) => r,
        Err(e) => {
            sess.close();
            return Err(e);
        }
    };

    let merged = merge_fn(&local_user, &remote.user_words, baseline.as_deref());
    let final_state = if merged != remote.user_words {
        match sess.update_wordbook(p, &merged) {
            Ok(updated) => updated,
            Err(e) => {
                sess.close();
                return Err(e);
            }
        }
    } else {
        remote
    };
    sess.close();

    apply_fn(
        uid,
        &merged,
        &final_state.system_words,
        &final_state.entries,
    )
    .map_err(WsRpcError::Protocol)?;

    Ok(final_state)
}

/// 连接 `/v1/status` 校验可达性与 `protocol` 版本是否受支持，同时返回服务端状态。
pub fn check_status_with_protocol(
    p: &RemotePairing,
    timeout: Duration,
) -> Result<(tls_pin::ServerStatus, &'static str), WsRpcError> {
    if !p.is_paired() {
        return Err(WsRpcError::NotPaired);
    }
    let mut last_err = None;
    for (ep, net) in p.candidates() {
        match fetch_status(ep, &p.fingerprint, &p.key, timeout) {
            Ok(StatusCheck::Ok(st)) => {
                if let Some(proto) = st.protocol {
                    if proto != SUPPORTED_PROTOCOL {
                        return Err(WsRpcError::ProtocolMismatch(proto));
                    }
                }
                return Ok((st, net));
            }
            Ok(StatusCheck::FingerprintMismatch) => return Err(WsRpcError::FingerprintMismatch),
            Ok(StatusCheck::Rejected(status, code)) => return Err(WsRpcError::Rejected(status, code)),
            Err(e) => last_err = Some(e.to_string()),
        }
    }
    Err(WsRpcError::Unreachable(
        last_err.unwrap_or_else(|| "unreachable".to_string()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn rfc6455_ws_accept_vector() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn frame_roundtrip_mask_and_lengths() {
        for len in [0usize, 1, 125, 126, 127, 65536] {
            let payload = vec![0x5Au8; len];
            let mask = [0x37, 0xFA, 0x21, 0x3D];
            let raw = encode_frame(OP_TEXT, &payload, Some(mask));
            let mut ws = WsStream::new(Cursor::new(raw), Vec::new());
            let (fin, op, decoded) = ws.read_frame().unwrap();
            assert!(fin);
            assert_eq!(op, OP_TEXT);
            assert_eq!(decoded, payload);
        }
    }

    #[test]
    fn pair_terminal_and_wordbook_message_shapes() {
        let p = RemotePairing {
            lan: "127.0.0.1:7860".into(),
            key: "KEY".into(),
            fingerprint: "a".repeat(64),
            user_id: "Gavin01".into(),
            device_id: "dev123".into(),
            device_name: "Office-PC".into(),
            ..Default::default()
        };
        let pair_msg = build_pair_terminal_msg("t1", &p, "482910");
        assert_eq!(pair_msg["header"]["action"], "pair-terminal");
        assert_eq!(pair_msg["header"]["task_id"], "t1");
        assert_eq!(pair_msg["payload"]["feiyin"]["user_id"], "Gavin01");
        assert_eq!(pair_msg["payload"]["feiyin"]["device_id"], "dev123");
        assert_eq!(pair_msg["payload"]["feiyin"]["device_name"], "Office-PC");
        assert_eq!(pair_msg["payload"]["feiyin"]["pair_code"], "482910");

        let get_msg = build_get_wordbook_msg("t2", &p);
        assert_eq!(get_msg["header"]["action"], "get-wordbook");
        assert!(get_msg["payload"]["feiyin"].get("pair_code").is_none());

        let upd_msg = build_update_wordbook_msg("t3", &p, &["飞音".into(), "FlashASR".into()]);
        assert_eq!(upd_msg["header"]["action"], "update-wordbook");
        assert_eq!(
            upd_msg["payload"]["user_words"],
            serde_json::json!(["飞音", "FlashASR"])
        );
        // 严禁传 system_words（API.md §5.6.1）
        assert!(upd_msg["payload"].get("system_words").is_none());
    }

    #[test]
    fn parse_wordbook_payload_extracts_entries_and_lists() {
        let payload = serde_json::json!({
            "user_id": "Gavin01",
            "user_count": 2,
            "system_count": 1,
            "user_words": ["飞音", "FlashASR"],
            "system_words": ["Qwen3"],
            "entries": [
                {
                    "word": "飞音",
                    "source": "user",
                    "hit_count": 5,
                    "created_at": "2026-12-21T00:00:00Z",
                    "last_used_at": "2026-12-21T01:00:00Z"
                },
                {
                    "word": "Qwen3",
                    "source": "system",
                    "hit_count": 2,
                    "created_at": "2026-12-21T00:00:00Z",
                    "last_used_at": null
                }
            ]
        });
        let res = parse_wordbook_payload(&payload);
        assert_eq!(res.user_id, "Gavin01");
        assert_eq!(res.user_words, vec!["飞音", "FlashASR"]);
        assert_eq!(res.system_words, vec!["Qwen3"]);
        assert_eq!(res.entries.len(), 2);
        assert_eq!(res.entries[0].hit_count, 5);
        assert_eq!(res.entries[1].last_used_at, None);
    }

    #[test]
    fn validation_blocks_bad_identity_before_network() {
        let bad_uid = RemotePairing {
            lan: "127.0.0.1:7860".into(),
            key: "KEY".into(),
            fingerprint: "a".repeat(64),
            user_id: "123".into(),
            device_id: "dev".into(),
            ..Default::default()
        };
        assert_eq!(
            pair_terminal(&bad_uid, "123456", Duration::from_secs(1)),
            Err(WsRpcError::InvalidUserId)
        );
        let mut ok_uid = bad_uid;
        ok_uid.user_id = "Gavin01".into();
        assert_eq!(
            pair_terminal(&ok_uid, "12ab56", Duration::from_secs(1)),
            Err(WsRpcError::InvalidPairCode)
        );
    }
}
