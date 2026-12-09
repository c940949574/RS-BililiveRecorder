//! 手写 WebSocket 客户端（RFC 6455 的客户端一半）。
//!
//! 为什么自己写：离线缓存里没有 `tungstenite`，而这里只需要"连 wss、发二进制、
//! 收二进制"三件事。B 站弹幕服务器是标准 WebSocket，没有扩展协商。
//!
//! 只做客户端该做的：发帧必须掩码、收帧不带掩码、Ping 自动回 Pong、
//! 支持 7/16/64 位长度和分片（continuation）。

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;

use crate::sha1::sha1;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// WebSocket 底下的字节流：明文 TCP 或 TLS。
///
/// `danmakuTransport` 的 `Ws`（2244 明文）和 `Wss`（443 TLS）走的是同一套
/// WebSocket 帧格式，只差有没有 TLS，所以把流抽出来，帧编解码完全共用。
pub enum Stream {
    Plain(TcpStream),
    Tls(native_tls::TlsStream<TcpStream>),
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => s.get_ref(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

pub struct Ws {
    stream: Stream,
    /// 握手时多读进来的字节（理论上为空，留着以防响应和首帧粘在一起）
    buf: Vec<u8>,
    pub host: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// 请求的地址族没找到可用地址，实际回落到系统默认（弹幕集群只有 v4 时会这样）
    pub fell_back: bool,
    closed: bool,
}

/// `networkTransportAllowedAddressFamily`：连服务器时只挑指定协议的地址。
///
/// System/Any 都是「不干预」，交给系统解析顺序；只有显式 Ipv4/Ipv6 才过滤。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Any,
    Ipv4,
    Ipv6,
}

impl Family {
    pub fn from_cfg(raw: &str) -> Family {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ipv4" => Family::Ipv4,
            "ipv6" => Family::Ipv6,
            _ => Family::Any,
        }
    }

    pub fn accept(self, a: &std::net::SocketAddr) -> bool {
        match self {
            Family::Any => true,
            Family::Ipv4 => a.is_ipv4(),
            Family::Ipv6 => a.is_ipv6(),
        }
    }

    /// 与 C# 的 `AllowedAddressFamily` 数值对齐（Any=0 / Ipv4=1 / Ipv6=2），
    /// 方便放进原子变量里给 HTTP 层的 DNS 解析钩子读。
    pub fn code(self) -> u8 {
        match self {
            Family::Any => 0,
            Family::Ipv4 => 1,
            Family::Ipv6 => 2,
        }
    }

    pub fn from_code(c: u8) -> Family {
        match c {
            1 => Family::Ipv4,
            2 => Family::Ipv6,
            _ => Family::Any,
        }
    }

    /// 日志/错误信息里用的名字
    pub fn name(self) -> &'static str {
        match self {
            Family::Any => "Any",
            Family::Ipv4 => "Ipv4",
            Family::Ipv6 => "Ipv6",
        }
    }
}

/// 按地址族筛选，`kept` 为空且用户指定了族时回落全部地址。
///
/// 为什么回落：B 站的弹幕集群（broadcastlv / *-comet）**只有 IPv4 记录**，
/// 用户把 `networkTransportAllowedAddressFamily` 设成 Ipv6 时一个地址都留不下。
/// C# 在这种情况下是「参数收了但 Ws/Wss 传输根本没用」——照常走 v4，用户无感；
/// Rust 若直接报错，弹幕就永久连不上。所以这里回落 + 让上层记一条 Warn，
/// 既保住可用性，又把「你的配置为啥没生效」写进日志。
fn filter_addrs(all: &[SocketAddr], family: Family) -> (Vec<SocketAddr>, bool) {
    if family == Family::Any {
        return (all.to_vec(), false);
    }
    let kept: Vec<_> = all.iter().copied().filter(|a| family.accept(a)).collect();
    if kept.is_empty() {
        (all.to_vec(), true)
    } else {
        (kept, false)
    }
}

/// 解析 → 按地址族筛选 → 8 秒超时连上，返回裸 TCP 与是否发生了地址族回落。
///
/// WebSocket（明文 / TLS）和 `danmakuTransport=Tcp`（2243 裸协议）都走这里，
/// 保证地址族过滤和超时行为一致，不会出现「ws 看配置、tcp 不看」的分叉。
pub fn connect_tcp(
    host: &str,
    port: u16,
    family: Family,
) -> Result<(TcpStream, bool), String> {
    let all: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("解析 {host}:{port} 失败: {e}"))?
        .collect();
    if all.is_empty() {
        return Err(format!("{host}:{port} 没有可用地址"));
    }
    let (addrs, fell_back) = filter_addrs(&all, family);
    let mut last_err = String::new();
    for a in &addrs {
        match TcpStream::connect_timeout(a, Duration::from_secs(8)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok((s, fell_back));
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("连接 {host}:{port} 失败: {last_err}"))
}

fn rand_key() -> [u8; 16] {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CTR: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678);
    let mut x = t ^ CTR.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let mut out = [0u8; 16];
    for chunk in out.chunks_mut(8) {
        // xorshift64*
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        chunk.copy_from_slice(&v.to_le_bytes()[..chunk.len()]);
    }
    out
}

impl Ws {
    /// 连 wss（TLS 上的 WebSocket）。`path` 形如 `/sub`。
    pub fn connect_wss(
        host: &str,
        port: u16,
        path: &str,
        ua: &str,
        origin: &str,
        family: Family,
    ) -> Result<Ws, String> {
        Self::connect(host, port, path, ua, origin, family, true)
    }

    /// 连 ws（明文 WebSocket）。`danmakuTransport=Ws` 走 2244 用这个。
    pub fn connect_plain(
        host: &str,
        port: u16,
        path: &str,
        ua: &str,
        origin: &str,
        family: Family,
    ) -> Result<Ws, String> {
        Self::connect(host, port, path, ua, origin, family, false)
    }

    pub fn connect(
        host: &str,
        port: u16,
        path: &str,
        ua: &str,
        origin: &str,
        family: Family,
        tls: bool,
    ) -> Result<Ws, String> {
        let (tcp, fell_back) = connect_tcp(host, port, family)?;
        let mut stream = if tls {
            let connector = native_tls::TlsConnector::builder()
                .build()
                .map_err(|e| format!("构造 TLS 失败: {e}"))?;
            Stream::Tls(
                connector
                    .connect(host, tcp)
                    .map_err(|e| format!("TLS 握手失败: {e}"))?,
            )
        } else {
            Stream::Plain(tcp)
        };

        let key = B64.encode(rand_key());
        let mut expect = Vec::with_capacity(key.len() + WS_GUID.len());
        expect.extend_from_slice(key.as_bytes());
        expect.extend_from_slice(WS_GUID.as_bytes());
        let accept = B64.encode(sha1(&expect));

        // 非默认端口必须写进 Host 头，否则服务端按 80/443 找不到虚拟主机
        let host_hdr = if port == 443 || port == 80 {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_hdr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Origin: {origin}\r\n\
             User-Agent: {ua}\r\n\
             \r\n"
        );
        if std::env::var("RS_WS_DEBUG").is_ok() {
            eprintln!("[ws] 握手请求 {host}:{port}\n{req}");
        }
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("发送握手请求失败: {e}"))?;
        stream.flush().ok();

        // 逐字节读响应头，避免把后续帧吃掉
        let mut head = Vec::with_capacity(512);
        let mut b = [0u8; 1];
        loop {
            match stream.read(&mut b) {
                Ok(0) => return Err("握手时连接被关闭".into()),
                Ok(_) => {
                    head.push(b[0]);
                    if head.len() >= 4 && &head[head.len() - 4..] == b"\r\n\r\n" {
                        break;
                    }
                    if head.len() > 8192 {
                        return Err("握手响应头过长".into());
                    }
                }
                Err(e) => return Err(format!("读握手响应失败: {e}")),
            }
        }
        let head = String::from_utf8_lossy(&head).to_string();
        let first = head.lines().next().unwrap_or("");
        if !first.contains("101") {
            return Err(format!("握手被拒: {first}"));
        }
        if !head.to_lowercase().contains(&accept.to_lowercase()) {
            return Err("握手校验失败：Sec-WebSocket-Accept 不匹配".into());
        }

        Ok(Ws {
            stream,
            buf: Vec::new(),
            host: host.to_string(),
            rx_bytes: 0,
            tx_bytes: 0,
            closed: false,
            fell_back,
        })
    }

    fn fill(&mut self, timeout: Duration) -> Result<bool, String> {
        // 一次尽量多读
        let mut tmp = [0u8; 16 * 1024];
        let _ = self.stream.tcp().set_read_timeout(Some(timeout));
        match self.stream.read(&mut tmp) {
            Ok(0) => {
                self.closed = true;
                Ok(false)
            }
            Ok(n) => {
                if std::env::var("RS_WS_DEBUG").is_ok() {
                    eprintln!("[ws] 收到 {n} 字节: {:02x?}", &tmp[..n.min(40)]);
                }
                self.rx_bytes += n as u64;
                self.buf.extend_from_slice(&tmp[..n]);
                Ok(true)
            }
            Err(e) => match e.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut => Ok(true),
                ErrorKind::Interrupted => Ok(true),
                _ => Err(format!("读帧失败: {e}")),
            },
        }
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode); // FIN + opcode

        let mask_bit = 0x80u8;
        match payload.len() {
            n if n < 126 => frame.push(mask_bit | n as u8),
            n if n <= 0xFFFF => {
                frame.push(mask_bit | 126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                frame.push(mask_bit | 127);
                frame.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }

        let mask = rand_key();
        // 掩码固定 4 字节。rand_key() 给的是 16 字节，只取前 4 个，
        // 多塞一个字节服务端就会把帧结构判为非法并直接断开（踩过）。
        frame.extend_from_slice(&mask[..4]);
        let start = frame.len();
        frame.extend_from_slice(payload);
        for i in 0..payload.len() {
            frame[start + i] ^= mask[i & 3];
        }

        self.tx_bytes += payload.len() as u64;
        if std::env::var("RS_WS_DEBUG").is_ok() {
            let head_len = frame.len() - payload.len();
            eprintln!(
                "[ws] 发送 opcode={opcode} body={} 帧头({})={:02x?}",
                payload.len(),
                head_len,
                &frame[..head_len]
            );
        }
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("写帧失败: {e}"))?;
        self.stream.flush().ok();
        Ok(())
    }

    pub fn send_binary(&mut self, data: &[u8]) -> Result<(), String> {
        self.send_frame(0x2, data)
    }

    /// 读一条完整消息。超时返回 Ok(None)，连接关闭返回 Err。
    pub fn read_message(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        if self.closed {
            return Err("连接已关闭".into());
        }
        let deadline = Instant::now() + timeout;
        let mut msg: Vec<u8> = Vec::new();
        let mut msg_open = false;

        loop {
            // 尝试从 buf 里解一个帧
            if let Some((fin, opcode, payload)) = self.take_frame()? {
                match opcode {
                    0x0 => {
                        // continuation
                        msg.extend_from_slice(&payload);
                        if fin {
                            return Ok(Some(std::mem::take(&mut msg)));
                        }
                    }
                    0x1 | 0x2 => {
                        if fin && !msg_open {
                            return Ok(Some(payload));
                        }
                        msg = payload;
                        msg_open = !fin;
                        if fin {
                            return Ok(Some(std::mem::take(&mut msg)));
                        }
                    }
                    0x8 => {
                        self.closed = true;
                        let _ = self.send_frame(0x8, &[]);
                        return Err("服务端关闭连接".into());
                    }
                    0x9 => {
                        // ping → pong
                        let _ = self.send_frame(0xA, &payload);
                    }
                    0xA => { /* pong，忽略 */ }
                    _ => { /* 未知 opcode，忽略 */ }
                }
                continue;
            }

            if Instant::now() >= deadline {
                return Ok(None);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let wait = if left > Duration::from_millis(300) {
                Duration::from_millis(300)
            } else {
                left
            };
            if !self.fill(wait)? {
                return Err("连接被对端关闭".into());
            }
            if Instant::now() >= deadline && self.buf.len() < 2 {
                return Ok(None);
            }
        }
    }

    /// 从缓冲区切一帧出来。数据不够返回 None（不消费）。
    fn take_frame(&mut self) -> Result<Option<(bool, u8, Vec<u8>)>, String> {
        let b = &self.buf;
        if b.len() < 2 {
            return Ok(None);
        }
        let fin = b[0] & 0x80 != 0;
        let opcode = b[0] & 0x0F;
        let masked = b[1] & 0x80 != 0;
        let len7 = (b[1] & 0x7F) as usize;

        let mut off = 2usize;
        let len: usize = match len7 {
            126 => {
                if b.len() < off + 2 {
                    return Ok(None);
                }
                let v = u16::from_be_bytes([b[off], b[off + 1]]) as usize;
                off += 2;
                v
            }
            127 => {
                if b.len() < off + 8 {
                    return Ok(None);
                }
                let mut a = [0u8; 8];
                a.copy_from_slice(&b[off..off + 8]);
                off += 8;
                u64::from_be_bytes(a) as usize
            }
            n => n,
        };

        let mask = if masked {
            if b.len() < off + 4 {
                return Ok(None);
            }
            let m = [b[off], b[off + 1], b[off + 2], b[off + 3]];
            off += 4;
            Some(m)
        } else {
            None
        };

        if b.len() < off + len {
            return Ok(None);
        }
        let mut payload = b[off..off + len].to_vec();
        if let Some(m) = mask {
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= m[i & 3];
            }
        }
        self.buf.drain(..off + len);
        Ok(Some((fin, opcode, payload)))
    }

    pub fn close(&mut self) {
        if !self.closed {
            let _ = self.send_frame(0x8, &[]);
            self.closed = true;
        }
        let _ = self.stream.tcp().shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_accept_matches_rfc_example() {
        // RFC 6455 第 1.3 节的官方例子
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let mut v = Vec::new();
        v.extend_from_slice(key.as_bytes());
        v.extend_from_slice(WS_GUID.as_bytes());
        assert_eq!(B64.encode(sha1(&v)), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn rand_key_is_not_constant() {
        let a = rand_key();
        let b = rand_key();
        assert_ne!(a, b);
    }

    /// 地址族配置：字符串解析要对齐 C# 的枚举名，未认识的按 Any 处理
    #[test]
    fn family_parses_config_names() {
        assert_eq!(Family::from_cfg("Ipv4"), Family::Ipv4);
        assert_eq!(Family::from_cfg("ipv6"), Family::Ipv6);
        assert_eq!(Family::from_cfg("Any"), Family::Any);
        assert_eq!(Family::from_cfg("System"), Family::Any, "System 等于不干预");
        assert_eq!(Family::from_cfg(""), Family::Any);
        assert_eq!(Family::from_cfg("乱写"), Family::Any);
    }

    /// 过滤：设 v4 就只剩 v4 的地址，不能因为 v6 排在前面就连 v6
    #[test]
    fn family_filters_resolved_addresses() {
        let v4: std::net::SocketAddr = "1.2.3.4:443".parse().unwrap();
        let v6: std::net::SocketAddr = "[::1]:443".parse().unwrap();
        assert!(Family::Ipv4.accept(&v4) && !Family::Ipv4.accept(&v6));
        assert!(Family::Ipv6.accept(&v6) && !Family::Ipv6.accept(&v4));
        assert!(Family::Any.accept(&v4) && Family::Any.accept(&v6));
    }

    /// 一个地址都留不下时回落系统默认，并且必须打上标记
    ///
    /// B 站弹幕集群只有 IPv4，用户设 Ipv6 时全靠这条回落才不至于弹幕全死；
    /// 标记必须为真，否则日志里看不出「配置没生效」的原因。
    #[test]
    fn family_falls_back_when_nothing_matches() {
        let v4: std::net::SocketAddr = "1.2.3.4:443".parse().unwrap();
        let v6: std::net::SocketAddr = "[240e:978:90d:1000::86]:443".parse().unwrap();

        let (kept, fb) = filter_addrs(&[v4, v6], Family::Any);
        assert_eq!(kept.len(), 2, "Any 不过滤");
        assert!(!fb, "Any 不算回落");

        let (kept, fb) = filter_addrs(&[v4, v6], Family::Ipv6);
        assert_eq!(kept, vec![v6], "有 v6 就只留 v6");
        assert!(!fb, "正常筛到地址不算回落");

        let (kept, fb) = filter_addrs(&[v4], Family::Ipv6);
        assert_eq!(kept, vec![v4], "全是 v4 时回落全部地址");
        assert!(fb, "回落必须打标记");

        let (kept, fb) = filter_addrs(&[v6], Family::Ipv4);
        assert_eq!(kept, vec![v6], "反向同理");
        assert!(fb);
    }
}
