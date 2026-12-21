//! ASR-SERVER-491 S8：终端侧证书钉扎（设计 §8.5）。
//!
//! 网关用自签证书，不走 CA 链：终端只认配对时记下的那一个指纹（证书 DER 的 SHA-256）。
//! 签名仍按 TLS 规范校验（证明对方确实持有该证书的私钥），只是「信谁」换成了指纹。
//! 手输配对时还不知道指纹 ⇒ [`probe_fingerprint`] 先取回来给用户确认一次（同 SSH 首次连接）。

use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};

use super::pairing::fingerprint;

/// 服务端支持的最高 HTTP / WebSocket 协议版本（API.md §11.1）。
pub const SUPPORTED_PROTOCOL: u32 = 1;

/// 自动模式下外网先连上后，再给内网的等待时间（内网优先，API.md §3.6）。
pub const LAN_GRACE: Duration = Duration::from_millis(300);

/// 只认一个指纹的校验器。`want = None` ⇒ 什么证书都收（只用于取指纹），并记下看到的指纹。
#[derive(Debug)]
pub struct PinnedCert {
    want: Option<String>,
    seen: Mutex<Option<String>>,
    algs: WebPkiSupportedAlgorithms,
}

impl PinnedCert {
    pub fn new(want: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            want: want.map(str::to_string),
            seen: Mutex::new(None),
            algs: provider().signature_verification_algorithms,
        })
    }

    /// 握手时对方出示的证书指纹（还没握手 ⇒ `None`）。
    pub fn seen(&self) -> Option<String> {
        self.seen.lock().ok().and_then(|g| g.clone())
    }

    /// 握手失败后判断：是不是因为证书换了（与配对时不一致）。
    pub fn mismatched(&self) -> bool {
        matches!((&self.want, self.seen()), (Some(w), Some(s)) if *w != s)
    }
}

impl ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = fingerprint(end_entity.as_ref());
        if let Ok(mut g) = self.seen.lock() {
            *g = Some(fp.clone());
        }
        match &self.want {
            Some(w) if *w != fp => Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            )),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// 显式用 ring（与全工程一致，不依赖进程级默认 provider 是否装过）。
fn provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// 终端 TLS 配置：只走 TLS 1.3（网关只开 1.3），证书按指纹认。
pub fn client_config(verifier: Arc<PinnedCert>) -> io::Result<Arc<ClientConfig>> {
    let cfg = ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// TLS 用的服务器名：`主机:端口` 里的主机（IPv6 去方括号）。证书按指纹认，名字只是协议必填项。
pub fn server_name(endpoint: &str) -> io::Result<ServerName<'static>> {
    let host = endpoint
        .rsplit_once(':')
        .map_or(endpoint, |(h, _)| h)
        .trim_start_matches('[')
        .trim_end_matches(']');
    ServerName::try_from(host.to_string())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad host"))
}

/// TCP 连接：主机名解析出的地址逐个试（IPv6 / IPv4 都可能有），每个地址 `timeout`。
pub fn tcp_connect(endpoint: &str, timeout: Duration) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
    for addr in endpoint.to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// 候选地址同时试 TCP；排在前面的优先（自动模式 = 内网在前）。返回 `(连接, 地址, "lan"|"wan")`。
/// 外网先通则等内网 [`LAN_GRACE`]，内网没来才用外网（API.md §3.6）。
pub fn race_tcp(
    candidates: &[(&str, &'static str)],
    timeout: Duration,
) -> io::Result<(TcpStream, String, &'static str)> {
    if candidates.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no endpoints"));
    }
    let (tx, rx) = mpsc::channel();
    for (rank, (endpoint, net)) in candidates.iter().enumerate() {
        let (tx, endpoint, net) = (tx.clone(), endpoint.to_string(), *net);
        std::thread::spawn(move || {
            let r = tcp_connect(&endpoint, timeout);
            let _ = tx.send((rank, endpoint, net, r));
        });
    }
    drop(tx);
    let mut best: Option<(TcpStream, String, &'static str)> = None;
    let mut deadline: Option<Instant> = None;
    let mut last_err: Option<io::Error> = None;
    loop {
        let msg = match deadline {
            None => rx.recv().ok(),
            Some(d) => rx
                .recv_timeout(d.saturating_duration_since(Instant::now()))
                .ok(),
        };
        let Some((rank, endpoint, net, r)) = msg else {
            break;
        };
        match r {
            Ok(s) if rank == 0 => return Ok((s, endpoint, net)),
            Ok(s) => {
                if best.is_none() {
                    best = Some((s, endpoint, net));
                    deadline = Some(Instant::now() + LAN_GRACE);
                }
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }
    best.ok_or_else(|| last_err.unwrap_or_else(|| io::Error::other("unreachable")))
}

pub type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

/// 已有 TCP 连接升级到 TLS 1.3 握手。
pub fn tls_wrap(
    mut tcp: TcpStream,
    endpoint: &str,
    verifier: &Arc<PinnedCert>,
    timeout: Duration,
) -> io::Result<TlsStream> {
    let config = client_config(Arc::clone(verifier))?;
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    let mut conn =
        rustls::ClientConnection::new(config, server_name(endpoint)?).map_err(io::Error::other)?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)?;
    }
    Ok(rustls::StreamOwned::new(conn, tcp))
}

/// TCP + TLS 握手（`want = None` 不校验指纹）。握手失败时校验器里仍留着对方指纹，供判断「证书换了」。
pub fn tls_connect(
    endpoint: &str,
    verifier: &Arc<PinnedCert>,
    timeout: Duration,
) -> io::Result<TlsStream> {
    let tcp = tcp_connect(endpoint, timeout)?;
    tls_wrap(tcp, endpoint, verifier, timeout)
}

/// 连上去只做 TLS 握手，取回对方证书指纹（手输配对的首次确认用；不发 key、不升级 WebSocket）。
pub fn probe_fingerprint(endpoint: &str, timeout: Duration) -> io::Result<String> {
    let verifier = PinnedCert::new(None);
    let mut s = tls_connect(endpoint, &verifier, timeout)?;
    s.conn.send_close_notify();
    let _ = s.conn.complete_io(&mut s.sock);
    verifier
        .seen()
        .ok_or_else(|| io::Error::other("no certificate"))
}

/// 「测试连接」的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessCheck {
    /// 握手通过（key 有效、服务在运行）。
    Ok,
    /// 证书与配对时记下的不一致。
    FingerprintMismatch,
    /// 网关拒绝：HTTP 状态 + 正文里的错误码（`InvalidKey` / `KeyRevoked` / `KeyExpired` / `ServicePaused`）。
    Rejected(u16, String),
}

/// 测试连接：证书钉扎 + WebSocket 升级握手（带 key），拿到 101 即断开。
///
/// 只走到握手：网关在握手里验 key，设备绑定与登录记录在 `run-task` 时才发生，所以测试不会记一次登录。
/// 网络不通 ⇒ `Err`。
pub fn check_access(
    endpoint: &str,
    fingerprint: &str,
    key: &str,
    timeout: Duration,
) -> io::Result<AccessCheck> {
    use std::io::{Read, Write};
    let verifier = PinnedCert::new(Some(fingerprint));
    let mut s = match tls_connect(endpoint, &verifier, timeout) {
        Ok(s) => s,
        Err(_) if verifier.mismatched() => return Ok(AccessCheck::FingerprintMismatch),
        Err(e) => return Err(e),
    };
    // 固定的 Sec-WebSocket-Key 即可：只看状态行，不继续走 WebSocket。
    let req = format!(
        "GET / HTTP/1.1\r\nHost: {endpoint}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
         Authorization: Bearer {key}\r\n\r\n"
    );
    s.write_all(req.as_bytes())?;
    s.flush()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    // 读到头部结束；拒绝时正文很短（错误码），网关随即断开，读到 EOF 为止。
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if buf.is_empty() => return Err(e),
            Err(_) => break,
        }
        if let Some(end) = find_header_end(&buf) {
            if status_code(&buf) == Some(101) || buf.len() > end + 64 || buf.len() > 8192 {
                break;
            }
        }
    }
    s.conn.send_close_notify();
    let _ = s.conn.complete_io(&mut s.sock);
    let code = status_code(&buf).ok_or_else(|| io::Error::other("bad response"))?;
    if code == 101 {
        return Ok(AccessCheck::Ok);
    }
    let body = find_header_end(&buf)
        .map(|e| String::from_utf8_lossy(&buf[e..]).trim().to_string())
        .unwrap_or_default();
    Ok(AccessCheck::Rejected(code, body))
}

/// FLASH-P3-C / API.md §7.1：flashasr `GET /v1/status` 返回的服务状态。
/// 旧版服务端缺 `protocol` / session 容量字段时为 `None`（按「未知」处理）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ServerStatus {
    pub engine_online: bool,
    pub local_realtime_ready: bool,
    /// 服务端开了大模型且填了地址和 key（输出优化 / 翻译在服务端可用）。
    pub llm_configured: bool,
    pub paused: bool,
    pub version: String,
    pub protocol: Option<u32>,
    pub max_sessions: Option<u32>,
    pub active_sessions: Option<u32>,
    pub free_sessions: Option<u32>,
}

/// FLASH-P3-C：「取服务状态」的结果（与 [`AccessCheck`] 同口径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusCheck {
    Ok(ServerStatus),
    /// 证书与配对时记下的不一致。
    FingerprintMismatch,
    /// 服务端拒绝：HTTP 状态 + 正文 `{"error":"…"}` 或纯文本里的错误码（如 401 `InvalidKey`）。
    Rejected(u16, String),
}

/// `POST /v1/profile/voiceprint/reset` 结果（API.md §7.2）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceprintResetCheck {
    Ok,
    FingerprintMismatch,
    Rejected(u16, String),
}

/// 状态响应最长字节数（正常不到 400 字节；超出说明对方不是 flashasr，读到这里就停）。
const MAX_STATUS_RESPONSE: usize = 64 * 1024;

fn read_http_response(s: &mut TlsStream) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if buf.is_empty() => return Err(e),
            // 对方回完直接断开（没发 close_notify）⇒ 已读到的照样解析。
            Err(_) => break,
        }
        if buf.len() > MAX_STATUS_RESPONSE {
            break;
        }
        if let Some(end) = find_header_end(&buf) {
            if matches!(content_length(&buf[..end]), Some(n) if buf.len() >= end + n) {
                break;
            }
        }
    }
    s.conn.send_close_notify();
    let _ = s.conn.complete_io(&mut s.sock);
    Ok(buf)
}

/// FLASH-P3-C：取服务状态：证书钉扎通过后才发 key（API.md §4.2 / §7.1，`Authorization: Bearer <key>`）。
pub fn fetch_status(
    endpoint: &str,
    fingerprint: &str,
    key: &str,
    timeout: Duration,
) -> io::Result<StatusCheck> {
    use std::io::Write;
    let verifier = PinnedCert::new(Some(fingerprint));
    let mut s = match tls_connect(endpoint, &verifier, timeout) {
        Ok(s) => s,
        Err(_) if verifier.mismatched() => return Ok(StatusCheck::FingerprintMismatch),
        Err(e) => return Err(e),
    };
    let req = format!(
        "GET /v1/status HTTP/1.1\r\nHost: {endpoint}\r\nAuthorization: Bearer {key}\r\n\
         Connection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes())?;
    s.flush()?;
    let buf = read_http_response(&mut s)?;
    parse_status_response(&buf).ok_or_else(|| io::Error::other("bad response"))
}

/// API.md §7.2：`POST /v1/profile/voiceprint/reset`，清空当前 `user_id` 声纹。
pub fn reset_voiceprint(
    endpoint: &str,
    fingerprint: &str,
    key: &str,
    timeout: Duration,
) -> io::Result<VoiceprintResetCheck> {
    use std::io::Write;
    let verifier = PinnedCert::new(Some(fingerprint));
    let mut s = match tls_connect(endpoint, &verifier, timeout) {
        Ok(s) => s,
        Err(_) if verifier.mismatched() => return Ok(VoiceprintResetCheck::FingerprintMismatch),
        Err(e) => return Err(e),
    };
    let req = format!(
        "POST /v1/profile/voiceprint/reset HTTP/1.1\r\nHost: {endpoint}\r\n\
         Authorization: Bearer {key}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes())?;
    s.flush()?;
    let buf = read_http_response(&mut s)?;
    parse_voiceprint_reset_response(&buf).ok_or_else(|| io::Error::other("bad response"))
}

/// 头部里的 `Content-Length`（不区分大小写；没有 / 不合法 ⇒ `None`）。
fn content_length(head: &[u8]) -> Option<usize> {
    String::from_utf8_lossy(head).lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse().ok())
            .flatten()
    })
}

fn parse_error_code(body: &[u8]) -> String {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(s) = v.get("error").and_then(|e| e.as_str()) {
            return s.to_string();
        }
    }
    let text = String::from_utf8_lossy(body).trim().to_string();
    if !text.is_empty()
        && text.len() <= 64
        && !text.contains('<')
        && text.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
    {
        return text;
    }
    String::new()
}

/// 解析 `/v1/status` 的 HTTP 响应：200 ⇒ 状态 JSON；其它 ⇒ 状态码 + 正文里的错误码。
/// 状态行 / 头部不完整、200 但正文不是状态 JSON ⇒ `None`。
fn parse_status_response(buf: &[u8]) -> Option<StatusCheck> {
    let code = status_code(buf)?;
    let end = find_header_end(buf)?;
    let mut body = &buf[end..];
    if let Some(n) = content_length(&buf[..end]) {
        body = &body[..n.min(body.len())];
    }
    if code == 200 {
        let v: serde_json::Value = serde_json::from_slice(body).ok()?;
        // 必须是对象（`null` / 数组等说明对方不是 flashasr）。
        v.is_object()
            .then(|| serde_json::from_value(v).ok().map(StatusCheck::Ok))
            .flatten()
    } else {
        Some(StatusCheck::Rejected(code, parse_error_code(body)))
    }
}

/// 解析 `POST /v1/profile/voiceprint/reset` 的 HTTP 响应。
fn parse_voiceprint_reset_response(buf: &[u8]) -> Option<VoiceprintResetCheck> {
    let code = status_code(buf)?;
    let end = find_header_end(buf)?;
    let mut body = &buf[end..];
    if let Some(n) = content_length(&buf[..end]) {
        body = &body[..n.min(body.len())];
    }
    if code == 200 {
        let v: serde_json::Value = serde_json::from_slice(body).ok()?;
        if v.get("reset").and_then(|r| r.as_bool()) == Some(true) {
            Some(VoiceprintResetCheck::Ok)
        } else {
            None
        }
    } else {
        Some(VoiceprintResetCheck::Rejected(code, parse_error_code(body)))
    }
}

fn find_header_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn status_code(b: &[u8]) -> Option<u16> {
    let line = b.split(|&c| c == b'\n').next()?;
    std::str::from_utf8(line)
        .ok()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn http_status_parsing() {
        let r = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 10\r\n\r\nKeyRevoked";
        assert_eq!(status_code(r), Some(401));
        let e = find_header_end(r).unwrap();
        assert_eq!(&r[e..], b"KeyRevoked");
        assert_eq!(
            status_code(b"HTTP/1.1 101 Switching Protocols\r\n"),
            Some(101)
        );
        assert_eq!(status_code(b"garbage"), None);
        assert_eq!(find_header_end(b"HTTP/1.1 101\r\n"), None);
    }

    /// FLASH-P3-C / API.md §7.1：`/v1/status` 响应解析（含 protocol 与并发容量字段）。
    #[test]
    fn status_response_parsing() {
        let body = r#"{"service":"flashasr","version":"0.1.0","protocol":1,"engine_online":true,"local_realtime_ready":true,"llm_configured":false,"paused":false,"max_sessions":8,"active_sessions":1,"free_sessions":7}"#;
        let ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ncontent-length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        assert_eq!(
            parse_status_response(ok.as_bytes()),
            Some(StatusCheck::Ok(ServerStatus {
                engine_online: true,
                local_realtime_ready: true,
                llm_configured: false,
                paused: false,
                version: "0.1.0".into(),
                protocol: Some(1),
                max_sessions: Some(8),
                active_sessions: Some(1),
                free_sessions: Some(7),
            }))
        );
        // 没有 Content-Length（读到 EOF）、缺字段 ⇒ 默认值 / None。
        let st = parse_status_response(
            b"HTTP/1.1 200 OK\r\n\r\n{\"llm_configured\":true,\"paused\":true}",
        );
        assert!(matches!(
            st,
            Some(StatusCheck::Ok(s))
                if s.llm_configured
                    && s.paused
                    && !s.engine_online
                    && s.protocol.is_none()
                    && s.free_sessions.is_none()
        ));
        // Content-Length 之后的多余字节不参与解析。
        assert!(matches!(
            parse_status_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}garbage"),
            Some(StatusCheck::Ok(_))
        ));
        let rej =
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 22\r\n\r\n{\"error\":\"InvalidKey\"}";
        assert_eq!(
            parse_status_response(rej),
            Some(StatusCheck::Rejected(401, "InvalidKey".into()))
        );
        assert_eq!(
            parse_status_response(b"HTTP/1.1 500 X\r\n\r\nInvalidKey"),
            Some(StatusCheck::Rejected(500, "InvalidKey".into()))
        );
        assert_eq!(
            parse_status_response(b"HTTP/1.1 500 X\r\n\r\n<html>oops</html>"),
            Some(StatusCheck::Rejected(500, String::new()))
        );
        assert_eq!(parse_status_response(b"HTTP/1.1 200 OK\r\n\r\nnull"), None);
        assert_eq!(
            parse_status_response(b"HTTP/1.1 200 OK\r\n"),
            None,
            "头部不完整"
        );
        assert_eq!(parse_status_response(b"garbage"), None);
        assert_eq!(
            content_length(b"HTTP/1.1 200 OK\r\nCONTENT-LENGTH: 7\r\n"),
            Some(7)
        );
        assert_eq!(content_length(b"HTTP/1.1 200 OK\r\n"), None);
    }

    #[test]
    fn voiceprint_reset_response_parsing() {
        assert_eq!(
            parse_voiceprint_reset_response(
                b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n{\"reset\":true}"
            ),
            Some(VoiceprintResetCheck::Ok)
        );
        assert_eq!(
            parse_voiceprint_reset_response(b"HTTP/1.1 200 OK\r\n\r\n{\"reset\":false}"),
            None
        );
        assert_eq!(
            parse_voiceprint_reset_response(
                b"HTTP/1.1 401 Unauthorized\r\n\r\n{\"error\":\"KeyRevoked\"}"
            ),
            Some(VoiceprintResetCheck::Rejected(401, "KeyRevoked".into()))
        );
    }

    #[test]
    fn race_tcp_prefers_first_candidate_and_falls_back() {
        let a = TcpListener::bind("127.0.0.1:0").unwrap();
        let b = TcpListener::bind("127.0.0.1:0").unwrap();
        let (ea, eb) = (
            a.local_addr().unwrap().to_string(),
            b.local_addr().unwrap().to_string(),
        );
        let t = Duration::from_secs(2);
        let (_, ep, net) = race_tcp(&[(&ea, "lan"), (&eb, "wan")], t).unwrap();
        assert_eq!((ep.as_str(), net), (ea.as_str(), "lan"));
        drop(a);
        let (_, ep, net) = race_tcp(&[(&ea, "lan"), (&eb, "wan")], t).unwrap();
        assert_eq!((ep.as_str(), net), (eb.as_str(), "wan"));
        drop(b);
        assert!(race_tcp(&[(&ea, "lan"), (&eb, "wan")], t).is_err());
    }

    #[test]
    fn server_name_from_endpoint() {
        assert!(matches!(
            server_name("192.168.1.5:7860").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name("[fe80::1]:7860").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name("asr.example.com:7860").unwrap(),
            ServerName::DnsName(_)
        ));
    }

    #[test]
    fn pinned_verifier_accepts_only_its_fingerprint() {
        let cert = CertificateDer::from(vec![1u8, 2, 3]);
        let name = ServerName::try_from("a.com").unwrap();
        let right = fingerprint(&[1, 2, 3]);
        let ok = PinnedCert::new(Some(&right));
        assert!(ok
            .verify_server_cert(&cert, &[], &name, &[], UnixTime::now())
            .is_ok());
        assert!(!ok.mismatched());
        let bad = PinnedCert::new(Some("00"));
        assert!(bad
            .verify_server_cert(&cert, &[], &name, &[], UnixTime::now())
            .is_err());
        assert!(bad.mismatched(), "证书换了要能认出来（提示重新配对）");
        let probe = PinnedCert::new(None);
        assert!(probe
            .verify_server_cert(&cert, &[], &name, &[], UnixTime::now())
            .is_ok());
        assert_eq!(probe.seen().as_deref(), Some(right.as_str()));
    }
}
