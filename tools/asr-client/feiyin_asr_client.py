#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""flashasr 识别服务 · Python 参考与测试客户端（API.md 0.1.0 / protocol=1）

契约：API.md（flashasr 0.1.0）。只用 Python 标准库，自带最小 WebSocket(RFC 6455) 与 HTTP Client。
同时覆盖：配对码解析、pair-terminal 绑定、get-wordbook / update-wordbook、GET /v1/status、
POST /v1/profile/voiceprint/reset、run-task（含 user_id/device_id/word_times）及 ≤20s Ping 保活。

用法示例
--------
1) 用连接码 + 用户ID + 6位配对码 完成首次终端绑定（推荐在 10 分钟配对窗内执行）：
    python3 feiyin_asr_client.py --code "flash-asr://pair?v=1&lan=192.168.1.5:7860&key=...&fp=..." \
        --user-id Gavin01 --pair --pair-code 482910

2) 识别一个 16k 单声道 16 位 WAV：
    python3 feiyin_asr_client.py --code "flash-asr://pair?v=1&..." --user-id Gavin01 --wav a.wav

3) 查询服务端状态 / 清空当前用户声纹 / 词库读写：
    python3 feiyin_asr_client.py --code "flash-asr://pair?..." --status
    python3 feiyin_asr_client.py --code "flash-asr://pair?..." --reset-voiceprint
    python3 feiyin_asr_client.py --code "flash-asr://pair?..." --user-id Gavin01 --get-wordbook
    python3 feiyin_asr_client.py --code "flash-asr://pair?..." --user-id Gavin01 --update-wordbook "飞音,FlashASR"

退出码
------
    0  成功
    2  参数 / 连接码 / user_id / pair_code 错误（含手输缺指纹却不是 --probe）
    3  收到 task-failed（错误码与提示打印到 stderr）
    4  HTTP/WS 握手或接口被拒（401 InvalidKey/KeyExpired/KeyRevoked，503 ServicePaused，protocol 不匹配等）
    5  证书指纹不符（§4.2；此时没有发出任何请求，key 未泄露）
    6  网络不通 / 超时 / 连接被服务端直接断开
    7  音频文件格式不合格（--wav 必须 16k 单声道 16 位）
    8  协议异常（连接意外断开、收到无法解析的消息等）
"""
import argparse
import base64
import hashlib
import ipaddress
import json
import os
import platform
import re
import secrets
import select
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
import uuid
import wave
from urllib.parse import unquote

# ---------------------------------------------------------------- 退出码
EXIT_OK = 0
EXIT_USAGE = 2
EXIT_TASK_FAILED = 3
EXIT_REJECTED = 4
EXIT_FP_MISMATCH = 5
EXIT_NETWORK = 6
EXIT_AUDIO = 7
EXIT_PROTOCOL = 8

DEFAULT_PORT = 7860                    # §3.1 缺端口补 7860
SUPPORTED_PROTOCOL = 1                 # §7.1 protocol=1
PAIR_PREFIX = "flash-asr://pair?"      # §3.1 新版连接码前缀
HANDSHAKE_TIMEOUT = 10.0               # §4.4 TLS + 升级须在 10 秒内完成
TCP_PROBE_TIMEOUT = 5.0
WAN_GRACE = 0.3                        # §2.1 外网先通后再等内网 300ms
PING_INTERVAL = 20.0                   # §4.4 ≤30 秒保活 Ping（含等终稿阶段）
FRAME_MS = 100                         # §5.4 建议每帧 100ms
SAMPLE_RATE = 16000                    # §5.4 只收 16000
FRAME_BYTES = SAMPLE_RATE * 2 * FRAME_MS // 1000  # 3200 字节
MAX_MESSAGE = 1 << 20                  # §4.4 单条消息上限 1 MiB
DEFAULT_DEVICE_NAME = "python-ref-client"
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"  # RFC 6455 §1.3
ID_FILE = os.path.join(os.path.dirname(os.path.abspath(__file__)), ".feiyin-client.json")

USER_ID_RE = re.compile(r"^[A-Za-z][A-Za-z0-9]{0,11}$")
PAIR_CODE_RE = re.compile(r"^\d{6}$")
DEVICE_ID_RE = re.compile(r"^[!-~]{1,32}$")


# ---------------------------------------------------------------- 异常
class ClientError(Exception):
    """带退出码的客户端错误；main() 统一转成退出码。"""
    exit_code = EXIT_PROTOCOL


class UsageError(ClientError):
    exit_code = EXIT_USAGE


class AudioFormatError(ClientError):
    exit_code = EXIT_AUDIO


class NetworkError(ClientError):
    exit_code = EXIT_NETWORK


class FingerprintMismatch(ClientError):
    exit_code = EXIT_FP_MISMATCH

    def __init__(self, expected, actual):
        super().__init__(f"证书指纹不符：配对时为 {expected}，实际为 {actual}。服务端证书变了，需要重新配对（§4.2）")
        self.expected, self.actual = expected, actual


class HandshakeRejected(ClientError):
    exit_code = EXIT_REJECTED

    def __init__(self, status, body):
        self.status, self.body = status, body
        super().__init__(f"请求被拒绝：HTTP {status}，错误码/正文：{body or '(空)'}")


class WebSocketClosed(ClientError):
    exit_code = EXIT_PROTOCOL

    def __init__(self, code=None, reason=""):
        self.code, self.reason = code, reason
        super().__init__(f"连接被对端关闭（code={code}, reason={reason!r}）")


# ================================================================ 配对与校验 §3
class Pairing:
    """配对结果：lan/wan 已规整为 `主机:端口`（空串 = 没有），key 已规整，fp 为小写 64 位十六进制（可空）。"""

    def __init__(self, lan="", wan="", key="", fp=""):
        self.lan, self.wan, self.key, self.fp = lan, wan, key, fp

    def __repr__(self):  # 不打印 key
        return f"Pairing(lan={self.lan!r}, wan={self.wan!r}, key=<{len(self.key)}字符>, fp={self.fp!r})"


def is_valid_user_id(user_id):
    return bool(USER_ID_RE.fullmatch((user_id or "").strip()))


def is_valid_pair_code(pair_code):
    return bool(PAIR_CODE_RE.fullmatch((pair_code or "").strip()))


def normalize_key(key):
    """§3.2：去掉所有空白和 `-`，转大写。"""
    return re.sub(r"[\s\-]+", "", key or "").upper()


def normalize_fp(fp):
    """§3.1：64 位十六进制，统一小写（容忍空白和冒号）。"""
    fp = re.sub(r"[\s:]+", "", fp or "").lower()
    if not re.fullmatch(r"[0-9a-f]{64}", fp):
        raise UsageError("指纹必须是 64 位十六进制（证书 DER 的 SHA-256）")
    return fp


def normalize_endpoint(s):
    """§3.1：`主机:端口`；缺端口补 7860；IPv6 须带方括号。空串返回空串。"""
    s = (s or "").strip()
    if not s:
        return ""
    if re.search(r"\s", s) or "/" in s:
        raise UsageError(f"地址格式不对：{s!r}")
    port = None
    if s.startswith("["):
        host_end = s.find("]")
        if host_end < 0:
            raise UsageError(f"IPv6 地址缺少右方括号：{s!r}")
        host = s[: host_end + 1]
        tail = s[host_end + 1:]
        if tail.startswith(":"):
            port = tail[1:]
        elif tail:
            raise UsageError(f"地址格式不对：{s!r}")
    else:
        if s.count(":") >= 2:
            raise UsageError(f"IPv6 主机须带方括号，如 [fe80::1]:7860：{s!r}")
        host, _, p = s.partition(":")
        port = p if ":" in s else None
    if host in ("", "[]"):
        raise UsageError(f"地址缺少主机：{s!r}")
    if port is None:
        port_n = DEFAULT_PORT
    else:
        if not port.isdigit() or not (0 < int(port) <= 65535):
            raise UsageError(f"端口不合法：{s!r}")
        port_n = int(port)
    return f"{host}:{port_n}"


def split_endpoint(ep):
    """`主机:端口` -> (主机, 端口)；IPv6 去掉方括号。"""
    if ep.startswith("["):
        host, _, rest = ep[1:].partition("]")
        return host, int(rest[1:])
    host, _, port = ep.rpartition(":")
    return host, int(port)


def _finish_pairing(lan, wan, key, fp, *, need_key, need_fp):
    lan, wan = normalize_endpoint(lan), normalize_endpoint(wan)
    if not lan and not wan:
        raise UsageError("内网 / 外网地址至少要有一个（§3.1）")
    key = normalize_key(key)
    if need_key and not key:
        raise UsageError("缺少 key（§3.1）")
    fp = normalize_fp(fp) if (fp or "").strip() else ""
    if need_fp and not fp:
        raise UsageError("连接码缺少 fp（§3.1 fp 必有）")
    return Pairing(lan, wan, key, fp)


def parse_pair_uri(code):
    """§3.1：解析 `flash-asr://pair?v=1&lan=..&wan=..&key=..&fp=..`。"""
    code = (code or "").strip()
    if not code.startswith(PAIR_PREFIX):
        raise UsageError(f"不是飞音连接码（应以 {PAIR_PREFIX} 开头）")
    fields = {}
    for kv in code[len(PAIR_PREFIX):].split("&"):
        k, _, v = kv.partition("=")
        fields[k] = unquote(v)
    if fields.get("v") != str(SUPPORTED_PROTOCOL):
        raise UsageError(f"连接码版本 v={fields.get('v')!r} 不支持（当前支持 {SUPPORTED_PROTOCOL}），请升级客户端（§3.1）")
    return _finish_pairing(
        fields.get("lan", ""),
        fields.get("wan", ""),
        fields.get("key", ""),
        fields.get("fp", ""),
        need_key=True,
        need_fp=True,
    )


def pairing_from_args(args):
    """--code 与 --lan/--wan/--key/--fp 二选一。手输时指纹可空（§3.2）。"""
    manual = any([args.lan, args.wan, args.key, args.fp])
    if args.code and manual:
        raise UsageError("--code 与 --lan/--wan/--key/--fp 只能二选一")
    if args.code:
        return parse_pair_uri(args.code)
    if not manual:
        raise UsageError("需要 --code，或 --lan/--wan 配合 --key（--probe 时可不给 key）")
    return _finish_pairing(
        args.lan or "",
        args.wan or "",
        args.key or "",
        args.fp or "",
        need_key=not args.probe,
        need_fp=False,
    )


# ================================================================ 本机身份 §3.3
def _user_backup_device_id_path():
    sysname = platform.system().lower()
    if sysname == "windows":
        base = os.environ.get("APPDATA") or os.path.expanduser("~")
    elif sysname == "darwin":
        base = os.path.expanduser("~/Library/Application Support")
    else:
        base = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
    return os.path.join(base, "feiyin-ime", "client-device-id")


def _hardware_fingerprint_id():
    """基于 CPU + 主板硬件标识生成稳定 16 位小写十六进制 ID；取不到时返回 None。"""
    parts = []
    sysname = platform.system().lower()
    try:
        if sysname == "linux":
            for p in (
                "/sys/class/dmi/id/board_serial",
                "/sys/class/dmi/id/product_uuid",
                "/etc/machine-id",
            ):
                if os.path.isfile(p):
                    with open(p, "r", encoding="utf-8", errors="ignore") as f:
                        val = f.read().strip()
                    if val:
                        parts.append(val)
        elif sysname == "darwin":
            r = subprocess.run(
                ["ioreg", "-rd1", "-c", "IOPlatformExpertDevice"],
                capture_output=True, text=True, timeout=2,
            )
            if r.returncode == 0 and r.stdout:
                m = re.search(r'"IOPlatformUUID"\s*=\s*"([^"]+)"', r.stdout)
                if m:
                    parts.append(m.group(1).strip())
        elif sysname == "windows":
            r = subprocess.run(
                ["wmic", "baseboard", "get", "serialnumber"],
                capture_output=True, text=True, timeout=2,
            )
            if r.returncode == 0 and r.stdout:
                parts.append(r.stdout.strip())
    except (OSError, subprocess.SubprocessError):
        pass
    if not parts:
        return None
    joined = "|".join(parts)
    return hashlib.sha256(joined.encode("utf-8")).hexdigest()[:16]


def load_device_id(path=ID_FILE, backup_path=None):
    """§3.3：优先从主路径（或用户目录备份）加载已有 device_id，否则按硬件标识（回退随机）生成 16 位 ID 并双备份。"""
    if backup_path is None and path == ID_FILE:
        backup_path = _user_backup_device_id_path()

    # 1. 主文件
    try:
        with open(path, "r", encoding="utf-8") as f:
            did = str(json.load(f).get("device_id", "")).strip()
        if did and DEVICE_ID_RE.fullmatch(did):
            return did
    except (OSError, ValueError, AttributeError):
        pass

    # 2. 用户配置目录备份
    did = ""
    if backup_path:
        try:
            with open(backup_path, "r", encoding="utf-8") as f:
                cand = f.read().strip()
            if cand and DEVICE_ID_RE.fullmatch(cand):
                did = cand
        except OSError:
            pass

    # 3. 硬件指纹 / 随机兜底（16 位小写 [a-z0-9]）
    if not did:
        did = _hardware_fingerprint_id() or "".join(
            secrets.choice("abcdefghijklmnopqrstuvwxyz0123456789") for _ in range(16)
        )

    try:
        parent = os.path.dirname(os.path.abspath(path))
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            json.dump({"device_id": did}, f)
    except OSError as e:
        print(f"[警告] 无法保存 device_id 到 {path}: {e}（下次可能因 DeviceMismatch 失效）", file=sys.stderr)

    if backup_path:
        try:
            os.makedirs(os.path.dirname(os.path.abspath(backup_path)), exist_ok=True)
            with open(backup_path, "w", encoding="utf-8") as f:
                f.write(did)
        except OSError:
            pass

    return did


# ================================================================ WebSocket (RFC 6455)
OP_CONT, OP_TEXT, OP_BIN, OP_CLOSE, OP_PING, OP_PONG = 0x0, 0x1, 0x2, 0x8, 0x9, 0xA


def apply_mask(data, key):
    n = len(data)
    if n == 0:
        return b""
    k = (key * (n // 4 + 1))[:n]
    return (int.from_bytes(data, "big") ^ int.from_bytes(k, "big")).to_bytes(n, "big")


def encode_frame(opcode, payload=b"", *, mask=True, fin=True, mask_key=None):
    b0 = (0x80 if fin else 0) | opcode
    n = len(payload)
    mbit = 0x80 if mask else 0
    if n < 126:
        head = struct.pack("!BB", b0, mbit | n)
    elif n < 65536:
        head = struct.pack("!BBH", b0, mbit | 126, n)
    else:
        head = struct.pack("!BBQ", b0, mbit | 127, n)
    if mask:
        key = mask_key if mask_key is not None else os.urandom(4)
        return head + key + apply_mask(payload, key)
    return head + payload


def read_frame(read_exact):
    b0, b1 = read_exact(2)
    fin = bool(b0 & 0x80)
    if b0 & 0x70:
        raise ClientError("收到带保留位的 WebSocket 帧（未协商扩展）")
    opcode = b0 & 0x0F
    masked = bool(b1 & 0x80)
    n = b1 & 0x7F
    if n == 126:
        (n,) = struct.unpack("!H", read_exact(2))
    elif n == 127:
        (n,) = struct.unpack("!Q", read_exact(8))
    if opcode >= 0x8 and (n > 125 or not fin):
        raise ClientError("非法控制帧（过长或被分片）")
    if n > MAX_MESSAGE * 4:
        raise ClientError(f"帧过大：{n} 字节")
    key = read_exact(4) if masked else None
    payload = read_exact(n) if n else b""
    if key:
        payload = apply_mask(payload, key)
    return fin, opcode, payload


def ws_accept_key(client_key):
    return base64.b64encode(hashlib.sha1((client_key + WS_GUID).encode("ascii")).digest()).decode("ascii")


class WebSocket:
    """已完成升级握手的连接。发送加锁，支持并发 Ping 保活与音视频收发。"""

    def __init__(self, sock, leftover=b"", timeout=65.0):
        self.sock = sock
        self.timeout = timeout
        self._buf = bytearray(leftover)
        self._io_lock = threading.Lock()
        self._closed = False
        sock.settimeout(0.0)

    def _wait_readable(self, deadline):
        pending = getattr(self.sock, "pending", None)
        if pending is not None and pending() > 0:
            return
        if time.monotonic() > deadline:
            raise socket.timeout("等待服务端数据超时")
        select.select([self.sock], [], [], 0.05)

    def _recv_some(self):
        deadline = time.monotonic() + self.timeout
        while True:
            self._wait_readable(deadline)
            with self._io_lock:
                try:
                    return self.sock.recv(65536)
                except (BlockingIOError, ssl.SSLWantReadError, ssl.SSLWantWriteError):
                    pass
            time.sleep(0.001)

    def _read_exact(self, n):
        while len(self._buf) < n:
            chunk = self._recv_some()
            if not chunk:
                raise WebSocketClosed(None, "TCP 连接被对端关闭")
            self._buf += chunk
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def _send(self, opcode, payload=b""):
        view = memoryview(encode_frame(opcode, payload, mask=True))
        deadline = time.monotonic() + max(self.timeout, 10.0)
        while view:
            with self._io_lock:
                try:
                    view = view[self.sock.send(view):]
                    continue
                except (BlockingIOError, ssl.SSLWantReadError, ssl.SSLWantWriteError):
                    pass
            if time.monotonic() > deadline:
                raise socket.timeout("发送超时")
            time.sleep(0.002)

    def send_text(self, text):
        self._send(OP_TEXT, text.encode("utf-8"))

    def send_json(self, obj):
        self.send_text(json.dumps(obj, ensure_ascii=False))

    def send_binary(self, data):
        self._send(OP_BIN, data)

    def send_ping(self, data=b""):
        self._send(OP_PING, data)

    def close(self, code=1000):
        if not self._closed:
            self._closed = True
            try:
                self._send(OP_CLOSE, struct.pack("!H", code))
            except OSError:
                pass
        try:
            self.sock.close()
        except OSError:
            pass

    def recv_message(self):
        msg_op, parts, total = None, [], 0
        while True:
            fin, op, payload = read_frame(self._read_exact)
            if op == OP_PING:
                self._send(OP_PONG, payload)
                continue
            if op == OP_PONG:
                continue
            if op == OP_CLOSE:
                code = struct.unpack("!H", payload[:2])[0] if len(payload) >= 2 else None
                reason = payload[2:].decode("utf-8", "replace")
                if not self._closed:
                    self._closed = True
                    try:
                        self._send(OP_CLOSE, payload[:2])
                    except OSError:
                        pass
                raise WebSocketClosed(code, reason)
            if op in (OP_TEXT, OP_BIN):
                if msg_op is not None:
                    raise ClientError("上一条分片消息未结束又来了新消息")
                msg_op = op
            elif op == OP_CONT:
                if msg_op is None:
                    raise ClientError("收到没有起始帧的续帧")
            else:
                raise ClientError(f"未知 WebSocket 操作码 {op:#x}")
            parts.append(payload)
            total += len(payload)
            if total > MAX_MESSAGE:
                raise ClientError("服务端消息超过 1MB 上限")
            if fin:
                return msg_op, b"".join(parts)


def _read_http_head(sock):
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            raise NetworkError("HTTP/WS 握手时连接被服务端断开（可能因连续鉴权失败被锁定，§4.3）")
        buf += chunk
        if len(buf) > 65536:
            raise ClientError("HTTP 响应头过长")
    head, _, rest = buf.partition(b"\r\n\r\n")
    lines = head.decode("latin-1").split("\r\n")
    m = re.match(r"HTTP/1\.[01] (\d{3})", lines[0])
    if not m:
        raise ClientError(f"不是合法的 HTTP 响应：{lines[0]!r}")
    headers = {}
    for ln in lines[1:]:
        k, _, v = ln.partition(":")
        headers[k.strip().lower()] = v.strip()
    return int(m.group(1)), headers, rest


def _read_http_body(sock, headers, rest, max_fallback=8192):
    body = rest
    try:
        want = int(headers.get("content-length", "-1"))
        while want >= 0 and len(body) < want:
            chunk = sock.recv(4096)
            if not chunk:
                break
            body += chunk
        if want >= 0:
            body = body[:want]
        else:
            while len(body) < max_fallback:
                chunk = sock.recv(4096)
                if not chunk:
                    break
                body += chunk
    except OSError:
        pass
    return body


def ws_upgrade(sock, host_header, key, path="/"):
    ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
    req = (
        f"GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n"
        f"Authorization: Bearer {key}\r\n\r\n"
    )
    sock.sendall(req.encode("ascii"))
    status, headers, rest = _read_http_head(sock)
    if status != 101:
        body = _read_http_body(sock, headers, rest, max_fallback=4096)
        raise HandshakeRejected(status, body.decode("utf-8", "replace").strip())
    if headers.get("sec-websocket-accept", "") != ws_accept_key(ws_key):
        raise ClientError("Sec-WebSocket-Accept 校验失败（对端不是合规的 WebSocket 服务端）")
    if headers.get("upgrade", "").lower() != "websocket":
        raise ClientError("响应缺少 Upgrade: websocket")
    return WebSocket(sock, rest)


# ================================================================ 连接与 HTTP §4 / §7
def tcp_probe(endpoint, timeout=TCP_PROBE_TIMEOUT):
    host, port = split_endpoint(endpoint)
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


def pick_endpoint(pairing, mode="auto", probe=tcp_probe, wan_grace=WAN_GRACE):
    if mode == "lan":
        if not pairing.lan:
            raise UsageError("--mode lan 但没有内网地址")
        return "lan", pairing.lan
    if mode == "wan":
        if not pairing.wan:
            raise UsageError("--mode wan 但没有外网地址")
        return "wan", pairing.wan
    if pairing.lan and not pairing.wan:
        return "lan", pairing.lan
    if pairing.wan and not pairing.lan:
        return "wan", pairing.wan
    eps = {"lan": pairing.lan, "wan": pairing.wan}
    res = {}

    def work(label):
        res[label] = bool(probe(eps[label]))

    for label in eps:
        threading.Thread(target=work, args=(label,), daemon=True).start()
    wan_ok_at = None
    while True:
        lan, wan = res.get("lan"), res.get("wan")
        if lan is True:
            return "lan", pairing.lan
        if lan is False:
            if wan is True:
                return "wan", pairing.wan
            if wan is False:
                raise NetworkError("内网、外网地址都连不上")
        elif wan is True:
            wan_ok_at = wan_ok_at or time.monotonic()
            if time.monotonic() - wan_ok_at >= wan_grace:
                return "wan", pairing.wan
        time.sleep(0.01)


def _tls_context():
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_3
    ctx.maximum_version = ssl.TLSVersion.TLSv1_3
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    return ctx


def tls_connect(endpoint, timeout=HANDSHAKE_TIMEOUT):
    host, port = split_endpoint(endpoint)
    try:
        raw = socket.create_connection((host, port), timeout=timeout)
    except OSError as e:
        raise NetworkError(f"连接 {endpoint} 失败：{e}")
    try:
        try:
            ipaddress.ip_address(host)
            sni = None
        except ValueError:
            sni = host
        tls = _tls_context().wrap_socket(raw, server_hostname=sni)
        tls.settimeout(timeout)
        der = tls.getpeercert(binary_form=True)
    except (ssl.SSLError, OSError) as e:
        raw.close()
        raise NetworkError(f"TLS 1.3 握手失败：{e}（服务端未开 TLS1.3，或同一 IP 连续 5 次鉴权失败被锁 10 分钟，§4.3）")
    return tls, hashlib.sha256(der).hexdigest()


def probe_fingerprint(endpoint, timeout=HANDSHAKE_TIMEOUT):
    tls, fp = tls_connect(endpoint, timeout)
    tls.close()
    return fp


def _connect_pinned_tls(endpoint, expected_fp, timeout=HANDSHAKE_TIMEOUT):
    tls, actual = tls_connect(endpoint, timeout)
    if actual.lower() != expected_fp.lower():
        tls.close()
        raise FingerprintMismatch(expected_fp.lower(), actual)
    return tls


def connect_pinned(endpoint, key, expected_fp, timeout=HANDSHAKE_TIMEOUT):
    tls = _connect_pinned_tls(endpoint, expected_fp, timeout)
    try:
        return ws_upgrade(tls, endpoint, key)
    except (HandshakeRejected, ClientError):
        tls.close()
        raise
    except OSError as e:
        tls.close()
        raise NetworkError(f"升级握手时网络错误：{e}")


def http_json_pinned(endpoint, method, path, key, expected_fp, timeout=HANDSHAKE_TIMEOUT):
    """§7：先钉扎指纹，再发 HTTP 请求；解析 JSON 响应或抛 HandshakeRejected。"""
    tls = _connect_pinned_tls(endpoint, expected_fp, timeout)
    try:
        req = (
            f"{method} {path} HTTP/1.1\r\nHost: {endpoint}\r\n"
            f"Authorization: Bearer {key}\r\n"
            + ("Content-Length: 0\r\n" if method == "POST" else "")
            + "Connection: close\r\n\r\n"
        )
        tls.sendall(req.encode("ascii"))
        status, headers, rest = _read_http_head(tls)
        body = _read_http_body(tls, headers, rest)
        text = body.decode("utf-8", "replace").strip()
        if status != 200:
            code = text
            try:
                parsed = json.loads(text)
                if isinstance(parsed, dict) and parsed.get("error"):
                    code = str(parsed["error"])
            except ValueError:
                pass
            raise HandshakeRejected(status, code)
        try:
            data = json.loads(text)
        except ValueError as e:
            raise ClientError(f"{path} 响应不是合法 JSON：{e}")
        if not isinstance(data, dict):
            raise ClientError(f"{path} 响应不是 JSON 对象")
        return data
    except (HandshakeRejected, ClientError):
        raise
    except OSError as e:
        raise NetworkError(f"请求 {path} 时网络错误：{e}")
    finally:
        try:
            tls.close()
        except OSError:
            pass


def fetch_status(endpoint, key, expected_fp, timeout=HANDSHAKE_TIMEOUT):
    """§7.1：请求 `GET /v1/status` 并校对 `protocol` 版本。"""
    data = http_json_pinned(endpoint, "GET", "/v1/status", key, expected_fp, timeout)
    proto = data.get("protocol")
    if proto is not None and proto != SUPPORTED_PROTOCOL:
        raise HandshakeRejected(
            426, f"ProtocolMismatch (server protocol={proto}, client supports {SUPPORTED_PROTOCOL})"
        )
    return data


def reset_voiceprint(endpoint, key, expected_fp, timeout=HANDSHAKE_TIMEOUT):
    """§7.2：请求 `POST /v1/profile/voiceprint/reset` 清空当前用户声纹。"""
    return http_json_pinned(endpoint, "POST", "/v1/profile/voiceprint/reset", key, expected_fp, timeout)


# ================================================================ 消息 §5
def _feiyin_identity(user_id, device_id, device_name, pair_code=None):
    info = {
        "user_id": user_id,
        "device_id": device_id,
        "device_name": device_name,
    }
    if pair_code:
        info["pair_code"] = str(pair_code).strip()
    return info


def build_pair_terminal(task_id, user_id, device_id, device_name, pair_code):
    """§5.6.1 (1)：pair-terminal。"""
    return {
        "header": {"action": "pair-terminal", "task_id": task_id},
        "payload": {
            "feiyin": _feiyin_identity(user_id, device_id, device_name, pair_code=pair_code),
        },
    }


def build_get_wordbook(task_id, user_id, device_id, device_name):
    """§5.6.1 (3)：get-wordbook。"""
    return {
        "header": {"action": "get-wordbook", "task_id": task_id},
        "payload": {"feiyin": _feiyin_identity(user_id, device_id, device_name)},
    }


def build_update_wordbook(task_id, user_id, device_id, device_name, user_words):
    """§5.6.1 (2)：update-wordbook（绝不发送 system_words）。"""
    return {
        "header": {"action": "update-wordbook", "task_id": task_id},
        "payload": {
            "feiyin": _feiyin_identity(user_id, device_id, device_name),
            "user_words": list(user_words),
        },
    }


def build_run_task(
    task_id,
    user_id,
    device_id,
    device_name,
    *,
    itn=True,
    punct=True,
    translate=False,
    word_times=True,
    pair_code=None,
    vocab=None,
):
    """§5.3 run-task。"""
    feiyin = _feiyin_identity(user_id, device_id, device_name, pair_code=pair_code)
    feiyin["word_times"] = bool(word_times)
    params = {
        "format": "pcm",
        "sample_rate": SAMPLE_RATE,
        "inverse_text_normalization_enabled": bool(itn),
        "punctuation_prediction_enabled": bool(punct),
        "translation_enabled": bool(translate),
        "feiyin": feiyin,
    }
    if vocab:
        params["vocabulary"] = list(vocab)
    return {
        "header": {"action": "run-task", "task_id": task_id, "streaming": "duplex"},
        "payload": {
            "task_group": "audio",
            "task": "asr",
            "function": "recognition",
            "model": "flashasr",
            "input": {},
            "parameters": params,
        },
    }


def build_finish_task(task_id):
    return {
        "header": {"action": "finish-task", "task_id": task_id, "streaming": "duplex"},
        "payload": {"input": {}},
    }


# ================================================================ 音频 §5.4
def load_wav_pcm(path):
    try:
        with wave.open(path, "rb") as w:
            ch, width, rate = w.getnchannels(), w.getsampwidth(), w.getframerate()
            if (ch, width, rate) != (1, 2, SAMPLE_RATE):
                raise AudioFormatError(
                    f"WAV 必须是 16kHz 单声道 16 位（§5.4），当前是 {rate}Hz / {ch} 声道 / {width * 8} 位；本客户端不重采样"
                )
            return w.readframes(w.getnframes())
    except (wave.Error, EOFError) as e:
        raise AudioFormatError(f"不是可读的 PCM WAV 文件：{e}")
    except OSError as e:
        raise AudioFormatError(f"读不了音频文件：{e}")


def load_pcm(path):
    try:
        with open(path, "rb") as f:
            data = f.read()
    except OSError as e:
        raise AudioFormatError(f"读不了音频文件：{e}")
    if len(data) % 2:
        data = data[:-1]
    return data


def iter_frames(pcm, frame_bytes=FRAME_BYTES):
    for i in range(0, len(pcm), frame_bytes):
        yield pcm[i:i + frame_bytes]


# ================================================================ 输出
class Printer:
    def __init__(self, as_json=False, out=None, err=None):
        self.as_json = as_json
        self.out = out or sys.stdout
        self.err = err or sys.stderr
        self._inline = False
        self._tty = (not as_json) and hasattr(self.out, "isatty") and self.out.isatty()

    def log(self, msg):
        print(msg, file=self.err)

    def event(self, ev):
        print(json.dumps(ev, ensure_ascii=False), file=self.out, flush=True)

    def preview(self, text, tentative):
        t = max(0, min(int(tentative or 0), len(text)))
        shown = text if t == 0 else f"{text[:-t]}【{text[-t:]}】"
        if self._tty:
            print(f"\r\x1b[2K预览: {shown}", end="", file=self.out, flush=True)
            self._inline = True
        else:
            print(f"[预览] {shown}", file=self.out, flush=True)

    def final(self, sentence, feiyin, translations, usage):
        if self._inline:
            print("", file=self.out)
            self._inline = False
        text = sentence.get("text", "")
        print(f"[终稿] {text if text else '(空：没听到有效语音)'}", file=self.out)
        words = sentence.get("words") or []
        srcs = (feiyin or {}).get("ts_source") or []
        if words:
            print("  逐词时间(ms)  词  ts_source", file=self.out)
            for i, w in enumerate(words):
                src = srcs[i] if i < len(srcs) else "?"
                print(
                    f"  {w.get('begin_time')}-{w.get('end_time')}  "
                    f"{w.get('text', '')}{w.get('punctuation', '')}  {src}",
                    file=self.out,
                )
        for tr in translations or []:
            print(f"[译文 {tr.get('lang')}] {tr.get('text', '')}", file=self.out)
        if usage and "duration" in usage:
            print(f"音频时长：{usage['duration']} 秒", file=self.out)
        self.out.flush()

    def end_inline(self):
        if self._inline:
            print("", file=self.out)
            self._inline = False


TASK_ERROR_HINTS = {
    "InvalidKey": "需要重新配对",
    "KeyExpired": "需要重新配对（配对超时）",
    "KeyRevoked": "需要重新配对（密钥已被撤销）",
    "DeviceMismatch": "设备标识与绑定不一致，需要重新配对",
    "InvalidPairCode": "6 位配对码无效或已过期，请核对后重新配对",
    "InvalidUserId": "user_id 格式错误（须字母开头 1~12 位字母或数字）",
    "UserMismatch": "user_id 与该终端已绑定的账号不一致",
    "MissingDeviceInfo": "缺少有效的 user_id / device_id / device_name",
    "ServicePaused": "对方已暂停接入，稍后再试",
    "ServiceBusy": "对方识别通路已满，稍后再试",
    "ModelNotReady": "对方识别模型尚未就绪",
    "EngineRestarted": "服务端识别引擎正在重启，可稍后重试",
    "InternalError": "服务端识别失败，可重试",
}


def _log_task_failed(printer, ev):
    h = ev.get("header", {})
    code = h.get("error_code", "?")
    printer.log(f"[task-failed] {code}: {h.get('error_message', '')}")
    hint = TASK_ERROR_HINTS.get(code)
    if hint:
        printer.log(f"提示：{hint}（§8）")


# ================================================================ 管理 RPC & 识别流程 §5 / §6
def run_ws_rpc(ws, msg, expected_event, printer):
    """发送管理动作（pair-terminal / get-wordbook / update-wordbook）并等待期望事件。"""
    tid = msg["header"]["task_id"]
    ws.send_json(msg)
    while True:
        op, data = ws.recv_message()
        if op != OP_TEXT:
            continue
        try:
            ev = json.loads(data.decode("utf-8"))
            h = ev["header"]
            name = h["event"]
        except (ValueError, KeyError, TypeError):
            printer.log(f"[协议异常] 无法解析的消息：{data[:200]!r}")
            return EXIT_PROTOCOL, None
        ev_tid = h.get("task_id") or ""
        if ev_tid and ev_tid != tid:
            continue
        if printer.as_json:
            printer.event(ev)
        if name == "task-failed":
            _log_task_failed(printer, ev)
            return EXIT_TASK_FAILED, ev
        if name == expected_event:
            return EXIT_OK, ev


def stream_audio(ws, pcm, task_id, fast, errors):
    try:
        t_next = time.monotonic()
        for frame in iter_frames(pcm):
            ws.send_binary(frame)
            if not fast:
                t_next += len(frame) / (SAMPLE_RATE * 2)
                delay = t_next - time.monotonic()
                if delay > 0:
                    time.sleep(delay)
        ws.send_json(build_finish_task(task_id))
    except Exception as e:
        errors.append(e)


def _start_ping_keepalive(ws, stop_event, interval=PING_INTERVAL, errors=None):
    """§4.4：周期发送 WebSocket Ping（包括等终稿阶段），防止 60 秒空闲断连。"""
    if interval <= 0:
        return None

    def loop():
        while not stop_event.wait(interval):
            try:
                ws.send_ping(b"keepalive")
            except Exception as e:
                if errors is not None:
                    errors.append(e)
                return

    t = threading.Thread(target=loop, daemon=True)
    t.start()
    return t


def run_recognition(ws, pcm, args, user_id, device_id, device_name, printer, ping_interval=PING_INTERVAL):
    task_id = uuid.uuid4().hex
    msg = build_run_task(
        task_id,
        user_id,
        device_id,
        device_name,
        itn=not args.no_itn,
        punct=not args.no_punct,
        translate=args.translate,
        word_times=args.word_times,
        pair_code=(args.pair_code or "").strip() or None,
        vocab=args.vocab_list,
    )
    stop_ping = threading.Event()
    ping_errors = []
    pinger = _start_ping_keepalive(ws, stop_ping, ping_interval, ping_errors)
    sender, errors = None, []
    try:
        ws.send_json(msg)
        while True:
            op, data = ws.recv_message()
            if op != OP_TEXT:
                continue
            try:
                ev = json.loads(data.decode("utf-8"))
                name = ev["header"]["event"]
            except (ValueError, KeyError, TypeError):
                printer.log(f"[协议异常] 无法解析的消息：{data[:200]!r}")
                return EXIT_PROTOCOL
            if printer.as_json:
                printer.event(ev)
            if name == "task-started":
                sender = threading.Thread(target=stream_audio, args=(ws, pcm, task_id, args.fast, errors), daemon=True)
                sender.start()
            elif name == "result-generated":
                out = ev.get("payload", {}).get("output", {})
                sentence, fy = out.get("sentence", {}), out.get("feiyin", {})
                if not printer.as_json:
                    if sentence.get("sentence_end"):
                        printer.final(sentence, fy, out.get("translations"), None)
                    else:
                        printer.preview(sentence.get("text", ""), fy.get("tentative", 0))
            elif name == "task-finished":
                if not printer.as_json:
                    usage = ev.get("payload", {}).get("usage") or {}
                    printer.end_inline()
                    if "duration" in usage:
                        print(f"音频时长：{usage['duration']} 秒", file=printer.out)
                if sender:
                    sender.join(timeout=2)
                return EXIT_OK
            elif name == "task-failed":
                printer.end_inline()
                _log_task_failed(printer, ev)
                return EXIT_TASK_FAILED
    finally:
        stop_ping.set()
        if pinger:
            pinger.join(timeout=1)


# ================================================================ 命令行
def build_parser():
    p = argparse.ArgumentParser(description="flashasr Python 参考客户端（API.md 0.1.0 / protocol=1）")
    p.add_argument("--code", help=f"连接码 {PAIR_PREFIX}...（§3.1）")
    p.add_argument("--lan", help="内网地址 主机[:端口]")
    p.add_argument("--wan", help="外网地址 主机[:端口]")
    p.add_argument("--key", help="终端 key（可带空白/连字符，大小写不限）")
    p.add_argument("--fp", help="服务端证书指纹（SHA-256 小写十六进制 64 位）")
    p.add_argument("--mode", choices=["auto", "lan", "wan"], default="auto", help="选地址方式（§2.1），默认 auto")

    p.add_argument("--user-id", help="用户 ID（字母开头，1~12 位字母或数字；管理与识别必填，§3.3）")
    p.add_argument("--pair-code", help="6 位数字配对码（远程终端首次绑定必填，§3.3）")
    p.add_argument("--device-id", help="本机 device_id（缺省读取/生成并持久化到 .feiyin-client.json 与用户配置目录备份）")
    p.add_argument("--device-name", default=DEFAULT_DEVICE_NAME, help=f"本机名称，默认 {DEFAULT_DEVICE_NAME}")

    act = p.add_mutually_exclusive_group()
    act.add_argument("--probe", action="store_true", help="只做 TLS 握手取回证书指纹并打印，不发 key")
    act.add_argument("--status", action="store_true", help="查询服务端 GET /v1/status 状态与会话余量（§7.1）")
    act.add_argument("--reset-voiceprint", action="store_true", help="请求 POST /v1/profile/voiceprint/reset 清空当前用户声纹（§7.2）")
    act.add_argument("--pair", action="store_true", help="执行 pair-terminal 绑定本机终端与用户（需要 --user-id 与 --pair-code）")
    act.add_argument("--get-wordbook", action="store_true", help="查询当前 user_id 词库（get-wordbook）")
    act.add_argument("--update-wordbook", help="覆盖上传全量 user_words（逗号分隔，update-wordbook）")
    act.add_argument("--wav", help="16k 单声道 16 位 WAV 文件")
    act.add_argument("--pcm", help="裸 16k s16le PCM 文件")

    p.add_argument("--fast", action="store_true", help="不按实时节奏，尽快发完")
    p.add_argument("--no-itn", action="store_true", help="关闭数字规整（§5.3）")
    p.add_argument("--no-punct", action="store_true", help="关闭标点（§5.3）")
    p.add_argument("--translate", action="store_true", help="终稿附译文（§5.3）")
    p.add_argument("--word-times", action=argparse.BooleanOptionalAction, default=True,
                   help="是否请求精确逐词时间戳（--no-word-times 关闭以加速终稿）")
    p.add_argument("--vocab", default="", help="额外热词，逗号分隔（§5.3 vocabulary）")
    p.add_argument("--json", action="store_true", help="事件 / 结果以 JSON 输出到 stdout")
    p.add_argument("--timeout", type=float, default=65.0, help="等待服务端事件的超时秒数，默认 65")
    return p


def main(argv=None, out=None, err=None):
    args = build_parser().parse_args(argv)
    printer = Printer(args.json, out, err)
    try:
        return _run(args, printer)
    except ClientError as e:
        printer.log(f"[错误] {e}")
        return e.exit_code
    except (socket.timeout, TimeoutError):
        printer.log("[错误] 等待服务端超时")
        return EXIT_NETWORK
    except OSError as e:
        printer.log(f"[错误] 网络错误：{e}")
        return EXIT_NETWORK


def _resolve_identity(args):
    user_id = (args.user_id or "").strip()
    if not is_valid_user_id(user_id):
        raise UsageError("需要有效的 --user-id（字母开头，1~12 位大小写字母或数字，§3.3）")
    device_id = (args.device_id or "").strip() or load_device_id()
    device_name = (args.device_name or "").strip()
    if not device_id or not DEVICE_ID_RE.fullmatch(device_id) or not device_name:
        raise UsageError("device_id（1~32 位非空白 ASCII）与 device_name 不能为空（§3.3）")
    return user_id, device_id, device_name


def _run(args, printer):
    args.vocab_list = [w.strip() for w in args.vocab.split(",") if w.strip()]
    pairing = pairing_from_args(args)

    is_audio = bool(args.wav or args.pcm)
    is_http = bool(args.status or args.reset_voiceprint)
    is_ws_rpc = bool(args.pair or args.get_wordbook or args.update_wordbook is not None)

    if not args.probe and not pairing.fp:
        raise UsageError("没有指纹：请先用 --probe 取回并与服务端核对，再用 --fp 传入（§3.2）")

    if not args.probe and not is_http and not is_ws_rpc and not is_audio:
        raise UsageError("请指定操作：--wav/--pcm 识别，--pair 绑定，--get-wordbook/--update-wordbook，--status，--reset-voiceprint，或 --probe")

    user_id = device_id = device_name = None
    if is_audio or is_ws_rpc:
        user_id, device_id, device_name = _resolve_identity(args)
        if args.pair or args.pair_code:
            pcode = (args.pair_code or "").strip()
            if not is_valid_pair_code(pcode):
                raise UsageError("--pair 需要有效的 6 位数字 --pair-code（§3.3）")
        elif args.pair:
            raise UsageError("--pair 必须提供 6 位数字 --pair-code")

    pcm = None
    if is_audio:
        pcm = load_wav_pcm(args.wav) if args.wav else load_pcm(args.pcm)

    label, endpoint = pick_endpoint(pairing, args.mode)
    printer.log(f"[连接] {label} {endpoint}")

    if args.probe:
        fp = probe_fingerprint(endpoint)
        print(fp, file=printer.out)
        if pairing.fp and pairing.fp != fp:
            raise FingerprintMismatch(pairing.fp, fp)
        return EXIT_OK

    if args.status:
        data = fetch_status(endpoint, pairing.key, pairing.fp, timeout=args.timeout)
        if printer.as_json:
            print(json.dumps(data, ensure_ascii=False), file=printer.out, flush=True)
        else:
            print(
                f"服务版本: {data.get('version', '?')} (protocol={data.get('protocol', '?')})\n"
                f"引擎在线: {data.get('engine_online')} | 模型就绪: {data.get('local_realtime_ready')} | "
                f"大模型: {data.get('llm_configured')} | 暂停: {data.get('paused')}\n"
                f"会话容量: max={data.get('max_sessions', '?')}, active={data.get('active_sessions', '?')}, "
                f"free={data.get('free_sessions', '?')}",
                file=printer.out,
                flush=True,
            )
        return EXIT_OK

    if args.reset_voiceprint:
        data = reset_voiceprint(endpoint, pairing.key, pairing.fp, timeout=args.timeout)
        if printer.as_json:
            print(json.dumps(data, ensure_ascii=False), file=printer.out, flush=True)
        else:
            print(f"声纹已重置：{data}", file=printer.out, flush=True)
        return EXIT_OK

    ws = connect_pinned(endpoint, pairing.key, pairing.fp)
    ws.timeout = args.timeout
    printer.log("[连接] 已升级为 WebSocket")
    try:
        if args.pair:
            msg = build_pair_terminal(uuid.uuid4().hex, user_id, device_id, device_name, args.pair_code.strip())
            rc, ev = run_ws_rpc(ws, msg, "terminal-paired", printer)
            if rc == EXIT_OK and not printer.as_json and ev:
                pl = ev.get("payload", {})
                print(
                    f"[绑定成功] terminal_id={pl.get('terminal_id')} user_id={pl.get('user_id')} "
                    f"device_id={pl.get('device_id')} device_name={pl.get('device_name')}",
                    file=printer.out,
                    flush=True,
                )
            return rc

        if args.get_wordbook:
            msg = build_get_wordbook(uuid.uuid4().hex, user_id, device_id, device_name)
            rc, ev = run_ws_rpc(ws, msg, "wordbook-result", printer)
            if rc == EXIT_OK and not printer.as_json and ev:
                pl = ev.get("payload", {})
                print(
                    f"[词库] user_id={pl.get('user_id')} 用户词条({len(pl.get('user_words', []))}): {pl.get('user_words')}\n"
                    f"      系统词条({len(pl.get('system_words', []))}): {pl.get('system_words')}",
                    file=printer.out,
                    flush=True,
                )
            return rc

        if args.update_wordbook is not None:
            words = [w.strip() for w in args.update_wordbook.split(",") if w.strip()]
            msg = build_update_wordbook(uuid.uuid4().hex, user_id, device_id, device_name, words)
            rc, ev = run_ws_rpc(ws, msg, "wordbook-updated", printer)
            if rc == EXIT_OK and not printer.as_json and ev:
                pl = ev.get("payload", {})
                print(
                    f"[词库已更新] user_id={pl.get('user_id')} 用户词条({len(pl.get('user_words', []))}): {pl.get('user_words')}",
                    file=printer.out,
                    flush=True,
                )
            return rc

        return run_recognition(ws, pcm, args, user_id, device_id, device_name, printer)
    except WebSocketClosed as e:
        printer.end_inline()
        printer.log(f"[错误] 连接被提前关闭：{e}")
        return EXIT_PROTOCOL
    finally:
        ws.close()


if __name__ == "__main__":
    sys.exit(main())
