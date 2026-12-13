//! B 站直播弹幕：服务器发现、协议解包、连接维持。
//!
//! 协议（与 C# 版逐字节对齐）：
//! ```text
//! 0        4      6      8       12       16
//! +--------+------+------+-------+--------+---------+
//! | 总长度 | 头长 | 版本 | 动作  | 固定1  |  body   |
//! | u32BE  | u16  | u16  | u32BE | u32BE  |         |
//! +--------+------+------+-------+--------+---------+
//! 动作：2=心跳 7=认证 5=消息
//! 版本：0/1=明文 JSON  2=zlib 压缩（body 内仍是同样的包头）  3=brotli
//! ```
//!
//! **关键决定**：认证包里我们声明 `protover = 2`，服务端就只发 zlib。
//! C# 声明 3 所以它必须解 brotli；我们离线装不到 brotli crate，
//! 声明 2 直接绕开，代价只是少收一些高压缩率的分包，弹幕内容完全一致。

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use flate2::read::{DeflateDecoder, ZlibDecoder};

use crate::ws::Ws;

pub const DEFAULT_API_HOST: &str = "https://api.live.bilibili.com";

/// `danmakuTransport`：对应 C# 的 `DanmakuTransportMode`，配置里存的是数字。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Random,
    Tcp,
    Ws,
    Wss,
}

impl Mode {
    /// 配置里的值：0=Random 1=Tcp 2=Ws 3=Wss（`/api/config/default` 返回 3）。
    /// 也接受名字，方便手改配置和写测试。
    pub fn from_cfg_num(n: i64) -> Mode {
        match n {
            1 => Mode::Tcp,
            2 => Mode::Ws,
            3 => Mode::Wss,
            _ => Mode::Random,
        }
    }

    pub fn from_cfg_str(s: &str) -> Mode {
        match s.trim().to_ascii_lowercase().as_str() {
            "tcp" => Mode::Tcp,
            "ws" => Mode::Ws,
            "wss" => Mode::Wss,
            _ => Mode::Random,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Random => "Random",
            Mode::Tcp => "Tcp",
            Mode::Ws => "Ws",
            Mode::Wss => "Wss",
        }
    }
}

/// 官方默认集群。getConf 没给可用地址时用它。
pub const DEFAULT_DM_HOST: &str = "broadcastlv.chat.bilibili.com";

/// 每个模式在 host 列表里对应的端口字段，以及没有该字段时的兜底端口
/// （与 C# `ModelExtensions.DefaultServers` 一致：Tcp 2243 / Ws 2244 / Wss 443）。
fn mode_port(mode: Mode) -> (&'static str, u16) {
    match mode {
        Mode::Tcp => ("port", 2243),
        Mode::Ws => ("ws_port", 2244),
        Mode::Wss => ("wss_port", 443),
        Mode::Random => ("wss_port", 443),
    }
}

/// 从时间戳取一个破随机数。只需要"每次不一定一样"，安全性无关。
fn pick_index(n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as usize)
        .unwrap_or(0);
    let x = t ^ (std::process::id() as usize).wrapping_mul(0x9E37_79B9);
    (x >> 7) % n
}

/// 在单个 host 条目上按模式挑端口。缺字段 / 端口为 0 返回 None，由调用方回落默认集群。
fn pick_port(h: &serde_json::Value, mode: Mode) -> Option<(Mode, u16)> {
    let get = |k: &str| {
        h.get(k)
            .and_then(|x| x.as_u64())
            .filter(|p| *p > 0)
            .map(|p| p as u16)
    };
    match mode {
        Mode::Tcp => get("port").map(|p| (Mode::Tcp, p)),
        Mode::Ws => get("ws_port").map(|p| (Mode::Ws, p)),
        Mode::Wss => get("wss_port").map(|p| (Mode::Wss, p)),
        Mode::Random => {
            // 三种都在的节点最理想；缺哪个就跳过哪个
            let mut opts = Vec::new();
            if let Some(p) = get("port") {
                opts.push((Mode::Tcp, p));
            }
            if let Some(p) = get("ws_port") {
                opts.push((Mode::Ws, p));
            }
            if let Some(p) = get("wss_port") {
                opts.push((Mode::Wss, p));
            }
            if opts.is_empty() {
                None
            } else {
                Some(opts[pick_index(opts.len())])
            }
        }
    }
}

/// 默认集群上按模式取端口（Random 随机三选一）
fn default_server(mode: Mode) -> (Mode, u16) {
    if mode == Mode::Random {
        let all = [(Mode::Tcp, 2243u16), (Mode::Ws, 2244), (Mode::Wss, 443)];
        return all[pick_index(all.len())];
    }
    let (_, port) = mode_port(mode);
    (mode, port)
}

#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub mode: Mode,
}

/// 本地生成 buvid3（与 C# 的 `Buvid.GenerateLocalId()` 同格式）：
/// `8-4-4-4-12` 位大写十六进制 + 5 位毫秒尾数 + `infoc`。
/// 服务端会把这个字符串当作访客标识，空字符串会被直接踢掉。
pub fn gen_buvid3() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    const CHARS: &[u8] = b"0123456789ABCDEF";

    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0xDEAD_BEEF);
    let mut x = seed ^ 0xA5A5_5A5A_1234_5678;
    let mut next = move || {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };

    let mut s = String::with_capacity(46);
    for (i, n) in [8usize, 4, 4, 4, 12].iter().enumerate() {
        if i > 0 {
            s.push('-');
        }
        for _ in 0..*n {
            let r = next();
            s.push(CHARS[(r >> 33) as usize & 0x0F] as char);
        }
    }
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    s.push_str(&format!("{:05}", ms % 100000));
    s.push_str("infoc");
    s
}

/// 问接口要弹幕服务器地址与 token。
///
/// **为什么要用老接口**：新接口 `/xlive/web-room/v1/index/getDanmuInfo`
/// 强制 wbi 签名（w_rid + wts），匿名请求一律 `code=-352`，实测连
/// 服务器下发的真 buvid3 都救不回来。老接口 `/room/v1/Danmu/getConf`
/// 至今仍然 `code=0`，不需要签名、不需要 cookie，返回的 host_server_list
/// 与 token 完全够用。先走老接口，失败再退回新接口（万一哪天老接口下线）。
/// 弹幕接口和握手用的 UA。B 站对明显不是浏览器的 UA 会降级处理，
/// 取 token 与连服务器时都带上同一个，别让两段链路看到两个身份。
pub const DM_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub fn fetch_server_info(
    c: &reqwest::blocking::Client,
    api_host: &str,
    room_id: i64,
    cookie: &str,
    mode: Mode,
) -> Result<ServerInfo, String> {
    // 新接口优先：老接口的匿名 token 只配匿名认证，服务端只推进场/榜单，
    // DANMU_MSG 一条都不给（2026-12 在 DYS 直播间对拍确认）。新接口要 wbi 签名，
    // 拿到的是登录态 token，认证再带上登录 uid 和 buvid3 才会进弹幕推送名单。
    if let Ok(data) = crate::wbi::fetch_danmu_data(c, api_host, room_id, cookie, DM_UA) {
        if let Ok(si) = server_from_data(&data, mode) {
            return Ok(si);
        }
    }

    // 新接口失败就回落老接口（匿名、不签名）：至少还有进场/榜单，不至于完全空转
    let legacy =
        format!("{api_host}/room/v1/Danmu/getConf?room_id={room_id}&platform=pc&room_type=0");
    let mut req = c
        .get(&legacy)
        .header("Referer", format!("https://live.bilibili.com/{room_id}"))
        .header("Origin", "https://live.bilibili.com");
    // 这里必须匿名请求：带 cookie 拿到的"登录 token"只认带 cookie 的握手和对应 uid，
    // 我们走的是裸握手，服务端认证后一句话不说直接关连接（uid=0 / uid=登录号实测都被关）。
    // 匿名 token + uid=0 才是稳定组合，代价是弹幕昵称可能被打码。
    let _ = cookie;
    let resp = req.send().map_err(|e| format!("请求 getConf 失败: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .map_err(|e| format!("读 getConf 响应失败: {e}"))?;
    if !status.is_success() {
        return Err(format!("getConf HTTP {status}: {}", truncate(&text, 200)));
    }
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("getConf 返回的不是 JSON: {e}"))?;
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
    if code != 0 {
        return Err(format!(
            "getConf 返回 code={code} message={}",
            v.get("message").and_then(|x| x.as_str()).unwrap_or("")
        ));
    }
    let data = v.get("data").ok_or("getConf 没有 data")?;
    server_from_data(data, mode)
}

/// 从接口 data 里挑服务器。新旧接口字段名不同（`host_server_list` / `host_list`），
/// 但元素结构和 token 位置一样，所以两边共用这一段。
fn server_from_data(data: &serde_json::Value, mode: Mode) -> Result<ServerInfo, String> {
    let token = data
        .get("token")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();

    // 老接口叫 host_server_list，新接口叫 host_list，两个都认
    let hosts = data
        .get("host_server_list")
        .or_else(|| data.get("host_list"))
        .and_then(|x| x.as_array())
        .ok_or("getConf 没有 host_server_list")?;

    // 优先挑 wss_port，没有就用 443。
    // 老 getConf 返回的列表里前几条是 *-comet.chat.bilibili.com（新集群），
    // 最后才是 broadcastlv.chat.bilibili.com（老集群）。实测（2026-12）：
    // 老集群连上后只回一个认证回执，之后一条业务消息都不推，弹幕文件会一直是
    // 空壳；新集群至少会推 INTERACT_WORD / WATCHED_CHANGE 这些。
    // 所以先挑 -comet，其次老集群，最后按服务端顺序取第一个。
    let pick = pick_host(hosts);
    if let Some(h) = pick {
        let host = h.get("host").and_then(|x| x.as_str()).unwrap_or("");
        if !host.is_empty() {
            // 该节点缺这个传输的端口时整体回落默认集群，不要「老集群的 host +
            // 猜的端口」这种半拉组合——猜错的端口只会白等超时。
            match pick_port(h, mode) {
                Some((m, port)) => {
                    return Ok(ServerInfo {
                        host: host.to_string(),
                        port,
                        token,
                        mode: m,
                    });
                }
                None => {
                    let (m, port) = default_server(mode);
                    return Ok(ServerInfo {
                        host: DEFAULT_DM_HOST.to_string(),
                        port,
                        token,
                        mode: m,
                    });
                }
            }
        }
    }
    Err("host_server_list 为空".into())
}

/// host 字段里是否含某段子串（getConf 的 host_server_list 元素）
fn host_contains(h: &serde_json::Value, needle: &str) -> bool {
    h.get("host")
        .and_then(|x| x.as_str())
        .map(|s| s.contains(needle))
        .unwrap_or(false)
}

/// 从 getConf 的 host_server_list 里挑一个：新集群（*-comet）优先，
/// 其次老集群 broadcastlv，最后按服务端给的顺序取第一个。
fn pick_host(hosts: &[serde_json::Value]) -> Option<&serde_json::Value> {
    hosts
        .iter()
        .find(|h| host_contains(h, "-comet"))
        .or_else(|| hosts.iter().find(|h| host_contains(h, "broadcastlv")))
        .or_else(|| hosts.first())
}

/// 拼一个协议包。
pub fn build_packet(action: u32, version: u16, body: &[u8]) -> Vec<u8> {
    let total = 16 + body.len();
    let mut p = Vec::with_capacity(total);
    p.extend_from_slice(&(total as u32).to_be_bytes());
    p.extend_from_slice(&16u16.to_be_bytes());
    p.extend_from_slice(&version.to_be_bytes());
    p.extend_from_slice(&action.to_be_bytes());
    p.extend_from_slice(&1u32.to_be_bytes());
    p.extend_from_slice(body);
    p
}

/// 一个解出来的包：动作 + 明文 body（已解压）。
#[derive(Debug, Clone)]
pub struct Packet {
    pub action: u32,
    pub body: Vec<u8>,
}

/// 把缓冲区里能解出来的包全部取走。
/// 解压失败不致命（记一条，跳过这个包），因为直播流偶发半包。
pub fn drain_packets(buf: &mut Vec<u8>, broken: &mut u64) -> Vec<Packet> {
    let mut out = Vec::new();
    loop {
        if buf.len() < 16 {
            break;
        }
        let total = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        let hlen = u16::from_be_bytes([buf[4], buf[5]]) as usize;
        let ver = u16::from_be_bytes([buf[6], buf[7]]);
        let action = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);

        // 长度异常（0 / 头比包大 / 超过 16MB）说明流已经错位，丢掉整段
        if total < 16 || hlen < 16 || hlen > total || total > 16 * 1024 * 1024 {
            *broken += 1;
            buf.clear();
            break;
        }
        if buf.len() < total {
            break;
        }
        let body = buf[hlen..total].to_vec();
        buf.drain(..total);

        match (ver, action) {
            (2, 5) => {
                // zlib 压缩，解出来的是若干完整包
                let mut inner = Vec::new();
                match ZlibDecoder::new(&body[..]).read_to_end(&mut inner) {
                    Ok(_) => {}
                    Err(_) => {
                        // 少数流是裸 deflate（无 2 字节 zlib 头），退一步再试
                        inner.clear();
                        if body.len() > 2 {
                            match DeflateDecoder::new(&body[2..]).read_to_end(&mut inner) {
                                Ok(_) => {}
                                Err(_) => {
                                    *broken += 1;
                                    continue;
                                }
                            }
                        } else {
                            *broken += 1;
                            continue;
                        }
                    }
                }
                let mut nested = drain_packets(&mut inner, broken);
                out.append(&mut nested);
            }
            (3, 5) => {
                // brotli：我们声明 protover=2，正常收不到；万一收到就跳过
                *broken += 1;
            }
            (_, 5) => out.push(Packet { action, body }),
            (_, 8) => {
                // 服务端要求重新认证
                out.push(Packet { action, body });
            }
            _ => {}
        }
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct ConnStats {
    pub msgs: u64,
    pub bytes: u64,
    pub broken: u64,
    pub pings: u64,
    /// 认证回执（action 8）条数：>0 说明服务端确实认了这条连接
    pub auth: u64,
}

/// 弹幕连接底下的一条链路。
///
/// `Tcp` 是裸协议（2243）：同样的 4 字节长度 + 16 字节头 + body，但没有 WebSocket 帧；
/// `Ws`/`Wss` 是 WebSocket 帧，帧里的 payload 才是协议包。收包之后两侧都汇进
/// 同一个 `buf` 走 `drain_packets`，所以上层逻辑完全不用区分。
enum Link {
    Ws(Ws),
    Raw(std::net::TcpStream),
}

impl Link {
    fn send(&mut self, data: &[u8]) -> Result<(), String> {
        match self {
            Link::Ws(w) => w.send_binary(data),
            Link::Raw(s) => {
                s.write_all(data)
                    .map_err(|e| format!("TCP 写包失败: {e}"))?;
                s.flush().ok();
                Ok(())
            }
        }
    }

    /// 读一段字节。超时返回 Ok(None)；对端关闭返回 Err。
    fn read_chunk(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        match self {
            Link::Ws(w) => w.read_message(timeout),
            Link::Raw(s) => {
                s.set_read_timeout(Some(timeout)).ok();
                let mut tmp = [0u8; 16 * 1024];
                match s.read(&mut tmp) {
                    Ok(0) => Err("弹幕 TCP 被对端关闭".into()),
                    Ok(n) => Ok(Some(tmp[..n].to_vec())),
                    Err(e) => match e.kind() {
                        std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted => Ok(None),
                        _ => Err(format!("读包失败: {e}")),
                    },
                }
            }
        }
    }

    fn close(&mut self) {
        match self {
            Link::Ws(w) => w.close(),
            Link::Raw(s) => {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

pub struct DanmakuConn {
    link: Link,
    pub room_id: i64,
    pub host: String,
    pub port: u16,
    pub mode: Mode,
    /// 地址族配置没找到可用地址、实际走了系统默认（弹幕集群只有 v4 时会为 true）
    pub fell_back: bool,
    pub stats: ConnStats,
    buf: Vec<u8>,
    last_ping: Instant,
    last_recv: Instant,
}

/// 构造弹幕鉴权包（action=7 的 body）。
///
/// `streamer_uid > 0` 表示 `danmakuAuthenticateWithStreamerUid` 打开：
/// 官方做法是把 uid 换成主播的，并删掉 `key` 与 `buvid`（Room.cs:606-626），
/// 否则服务端仍按普通观众下发。
fn auth_packet(
    uid: i64,
    room_id: i64,
    buvid: &str,
    token: &str,
    protover: u16,
    streamer_uid: i64,
) -> serde_json::Value {
    let mut v = serde_json::json!({
        "uid": uid,
        "roomid": room_id,
        "protover": protover,  // 2=只要 zlib；3=brotli（靠环境变量切换，排查用）
        // 登录态认证要把 buvid3 一起送上去，服务端拿它做设备指纹；
        // 只有「主播视角」(streamer_uid > 0) 那支才必须把 key 和 buvid 摘掉
        "buvid": buvid,
        "platform": "web",
        "type": 2,
        "key": token,
    });
    if streamer_uid > 0 {
        v["uid"] = serde_json::json!(streamer_uid);
        if let Some(o) = v.as_object_mut() {
            o.remove("key");
            o.remove("buvid");
        }
    }
    v
}

/// 从 cookie 串里取某个键的值（`k=v; k2=v2`）。
fn cookie_get(cookie: &str, key: &str) -> Option<String> {
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix(key) {
            if let Some(v) = rest.strip_prefix('=') {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// 登录态下的 uid（`DedeUserID`）。0 表示匿名。
pub fn uid_from_cookie(cookie: &str) -> i64 {
    cookie_get(cookie, "DedeUserID")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

impl DanmakuConn {
    pub fn connect(
        c: &reqwest::blocking::Client,
        api_host: &str,
        room_id: i64,
        buvid: &str,
        ua: &str,
    ) -> Result<DanmakuConn, String> {
        Self::connect_with_cookie(c, api_host, room_id, buvid, ua, "")
    }

    /// 带 cookie 连接：有登录态时服务端才会返回真实昵称和 uid。
    ///
    /// `auth_uid`：`danmakuAuthenticateWithStreamerUid` 打开时传主播 uid，
    /// 官方行为是把鉴权包里的 uid 换成主播的，并且**去掉 key 和 buvid**
    /// （Room.cs:606-626），否则服务端按普通观众身份处理。
    pub fn connect_with_cookie(
        c: &reqwest::blocking::Client,
        api_host: &str,
        room_id: i64,
        buvid: &str,
        ua: &str,
        cookie: &str,
    ) -> Result<DanmakuConn, String> {
        Self::connect_full(
            c,
            api_host,
            room_id,
            buvid,
            ua,
            cookie,
            0,
            crate::ws::Family::Any,
            Mode::Wss,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect_full(
        c: &reqwest::blocking::Client,
        api_host: &str,
        room_id: i64,
        buvid: &str,
        ua: &str,
        cookie: &str,
        streamer_uid: i64,
        family: crate::ws::Family,
        mode: Mode,
    ) -> Result<DanmakuConn, String> {
        let info = fetch_server_info(c, api_host, room_id, cookie, mode)?;
        let (mut link, fell_back) = match info.mode {
            // 裸 TCP：没有 HTTP 升级、没有帧，连上直接发协议包
            Mode::Tcp => {
                let (s, fb) = crate::ws::connect_tcp(&info.host, info.port, family)
                    .map_err(|e| format!("连弹幕服务器 {}:{} 失败: {e}", info.host, info.port))?;
                (Link::Raw(s), fb)
            }
            Mode::Ws => {
                let w = Ws::connect_plain(
                    &info.host,
                    info.port,
                    "/sub",
                    ua,
                    "https://live.bilibili.com",
                    family,
                )
                .map_err(|e| format!("连弹幕服务器 {}:{} 失败: {e}", info.host, info.port))?;
                let fb = w.fell_back;
                (Link::Ws(w), fb)
            }
            _ => {
                let w = Ws::connect_wss(
                    &info.host,
                    info.port,
                    "/sub",
                    ua,
                    "https://live.bilibili.com",
                    family,
                )
                .map_err(|e| format!("连弹幕服务器 {}:{} 失败: {e}", info.host, info.port))?;
                let fb = w.fell_back;
                (Link::Ws(w), fb)
            }
        };
        let protover: u16 = std::env::var("RS_DM_PROTOVER")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);

        // buvid 优先用 cookie 里的，其次用调用方给的，最后本地生成
        let buvid_eff = cookie_get(cookie, "buvid3").unwrap_or_else(|| {
            if buvid.is_empty() {
                gen_buvid3()
            } else {
                buvid.to_string()
            }
        });
        // 登录态下用真实 uid：token 是新接口按登录身份签的，认证里的 uid 跟它
        // 对不上服务端会一句话不说直接关连接。没 cookie 时才退回 0（匿名）。
        let uid = uid_from_cookie(cookie);

        let auth = auth_packet(
            uid,
            room_id,
            &buvid_eff,
            &info.token,
            protover,
            streamer_uid,
        );
        link.send(&build_packet(7, 1, auth.to_string().as_bytes()))
            .map_err(|e| format!("发认证包失败: {e}"))?;
        link.send(&build_packet(2, 1, b""))
            .map_err(|e| format!("发心跳失败: {e}"))?;

        Ok(DanmakuConn {
            link,
            room_id,
            host: info.host.clone(),
            port: info.port,
            mode: info.mode,
            fell_back,
            stats: ConnStats::default(),
            buf: Vec::new(),
            last_ping: Instant::now(),
            last_recv: Instant::now(),
        })
    }

    pub fn ws_host(&self) -> &str {
        &self.host
    }

    pub fn ws_port(&self) -> u16 {
        self.port
    }

    /// 收一轮，`on_json` 收到每条明文 JSON。
    /// 返回本轮的包数；超时返回 Ok(0)。
    pub fn pump(
        &mut self,
        timeout: Duration,
        on_json: &mut dyn FnMut(&str),
    ) -> Result<usize, String> {
        // 30 秒一次心跳
        if self.last_ping.elapsed() >= Duration::from_secs(30) {
            self.link
                .send(&build_packet(2, 1, b""))
                .map_err(|e| format!("发心跳失败: {e}"))?;
            self.last_ping = Instant::now();
            self.stats.pings += 1;
        }

        let mut n = 0usize;
        match self.link.read_chunk(timeout)? {
            None => {}
            Some(data) => {
                self.last_recv = Instant::now();
                self.stats.bytes += data.len() as u64;
                self.buf.extend_from_slice(&data);
                let packets = drain_packets(&mut self.buf, &mut self.stats.broken);
                for p in packets {
                    match p.action {
                        5 => {
                            self.stats.msgs += 1;
                            n += 1;
                            if let Ok(s) = std::str::from_utf8(&p.body) {
                                on_json(s);
                            }
                        }
                        // action 8 是认证回执：body 形如 {"code":0}
                        // 成功就该继续收，只有 code 非 0 才算失败。
                        8 => {
                            self.stats.auth += 1;
                            let s = String::from_utf8_lossy(&p.body).to_string();
                            let ok = serde_json::from_str::<serde_json::Value>(&s)
                                .ok()
                                .and_then(|v| v.get("code").and_then(|c| c.as_i64()))
                                .map(|c| c == 0)
                                .unwrap_or(true);
                            if !ok {
                                return Err(format!("认证被拒: {}", truncate(&s, 120)));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(n)
    }

    pub fn idle_for(&self) -> Duration {
        self.last_recv.elapsed()
    }

    pub fn close(&mut self) {
        self.link.close();
    }
}

fn truncate(s: &str, n: usize) -> String {
    let mut out: String = s.chars().take(n).collect();
    if s.chars().count() > n {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 选节点：新集群（*-comet）优先，老集群兜底，再不行取第一个
    #[test]
    fn picks_new_cluster_before_legacy() {
        let both = vec![
            serde_json::json!({"host": "broadcastlv.chat.bilibili.com", "wss_port": 443}),
            serde_json::json!({"host": "zj-cn-live-comet.chat.bilibili.com", "wss_port": 443}),
        ];
        assert_eq!(
            pick_host(&both).unwrap()["host"],
            "zj-cn-live-comet.chat.bilibili.com",
            "有 -comet 就必须先选它：老集群连上只回认证回执，一条消息都不推"
        );

        let only_old = vec![serde_json::json!({"host": "broadcastlv.chat.bilibili.com"})];
        assert_eq!(
            pick_host(&only_old).unwrap()["host"],
            "broadcastlv.chat.bilibili.com"
        );

        let odd = vec![serde_json::json!({"host": "x.example.com"})];
        assert_eq!(pick_host(&odd).unwrap()["host"], "x.example.com");

        assert!(pick_host(&[]).is_none());
    }

    /// 默认：用观众自己的 uid，key/buvid 都在
    #[test]
    fn auth_packet_keeps_viewer_identity_by_default() {
        let v = auth_packet(10086, 1234, "buv-abc", "token-xyz", 2, 0);
        assert_eq!(v["uid"], 10086);
        assert_eq!(v["roomid"], 1234);
        assert_eq!(v["key"], "token-xyz");
        assert_eq!(v["buvid"], "buv-abc");
    }

    /// 开关打开：uid 换成主播，key 与 buvid 必须消失（官方语义）
    #[test]
    fn auth_packet_switches_to_streamer_uid() {
        let v = auth_packet(10086, 1234, "buv-abc", "token-xyz", 2, 777777);
        assert_eq!(v["uid"], 777777, "uid 要换成主播的");
        let o = v.as_object().unwrap();
        assert!(!o.contains_key("key"), "key 必须删掉");
        assert!(!o.contains_key("buvid"), "buvid 必须删掉");
        // roomid 等其他字段要保留，删多了服务端直接拒绝
        assert_eq!(v["roomid"], 1234);
        assert_eq!(v["platform"], "web");
    }

    #[test]
    fn packet_layout_is_big_endian() {
        let p = build_packet(7, 1, b"{}");
        assert_eq!(&p[0..4], &[0, 0, 0, 18]);
        assert_eq!(&p[4..6], &[0, 16]);
        assert_eq!(&p[6..8], &[0, 1]);
        assert_eq!(&p[8..12], &[0, 0, 0, 7]);
        assert_eq!(&p[12..16], &[0, 0, 0, 1]);
        assert_eq!(&p[16..], b"{}");
    }

    #[test]
    fn drain_plain_packet() {
        let mut buf = build_packet(5, 0, b"{\"cmd\":\"DANMU_MSG\"}");
        let mut broken = 0;
        let ps = drain_packets(&mut buf, &mut broken);
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].action, 5);
        assert_eq!(ps[0].body, b"{\"cmd\":\"DANMU_MSG\"}");
        assert!(buf.is_empty());
        assert_eq!(broken, 0);
    }

    #[test]
    fn drain_zlib_packet() {
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let inner = build_packet(5, 0, b"{\"cmd\":\"A\"}");
        let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&inner).unwrap();
        let compressed = enc.finish().unwrap();

        let mut outer = Vec::new();
        let total = 16 + compressed.len();
        outer.extend_from_slice(&(total as u32).to_be_bytes());
        outer.extend_from_slice(&16u16.to_be_bytes());
        outer.extend_from_slice(&2u16.to_be_bytes()); // version 2 = zlib
        outer.extend_from_slice(&5u32.to_be_bytes());
        outer.extend_from_slice(&1u32.to_be_bytes());
        outer.extend_from_slice(&compressed);

        let mut broken = 0;
        let ps = drain_packets(&mut outer, &mut broken);
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].body, b"{\"cmd\":\"A\"}");
        assert_eq!(broken, 0);
    }

    #[test]
    fn drain_handles_half_packet() {
        let full = build_packet(5, 0, b"{\"cmd\":\"X\"}");
        let mut buf = full[..10].to_vec();
        let mut broken = 0;
        let ps = drain_packets(&mut buf, &mut broken);
        assert!(ps.is_empty());
        assert_eq!(buf.len(), 10, "半包必须原样留着等后续字节");
    }

    /// `danmakuTransport` 存的是 C# 枚举数字：0=Random 1=Tcp 2=Ws 3=Wss
    #[test]
    fn transport_parses_config_numbers() {
        assert_eq!(Mode::from_cfg_num(0), Mode::Random);
        assert_eq!(Mode::from_cfg_num(1), Mode::Tcp);
        assert_eq!(Mode::from_cfg_num(2), Mode::Ws);
        assert_eq!(Mode::from_cfg_num(3), Mode::Wss, "默认值 3 必须是 wss");
        assert_eq!(Mode::from_cfg_num(99), Mode::Random, "越界按随机处理");
        assert_eq!(Mode::from_cfg_num(-1), Mode::Random);
        // 手改配置写成名字也认
        assert_eq!(Mode::from_cfg_str("tcp"), Mode::Tcp);
        assert_eq!(Mode::from_cfg_str("WS"), Mode::Ws);
        assert_eq!(Mode::from_cfg_str("wss"), Mode::Wss);
        assert_eq!(Mode::from_cfg_str("瞎写"), Mode::Random);
    }

    /// 三种传输各自的端口：Tcp 取 port、Ws 取 ws_port、Wss 取 wss_port
    #[test]
    fn port_follows_transport_mode() {
        let h = serde_json::json!({
            "host": "x.chat.bilibili.com",
            "port": 2243, "ws_port": 2244, "wss_port": 443
        });
        assert_eq!(pick_port(&h, Mode::Tcp), Some((Mode::Tcp, 2243)));
        assert_eq!(pick_port(&h, Mode::Ws), Some((Mode::Ws, 2244)));
        assert_eq!(pick_port(&h, Mode::Wss), Some((Mode::Wss, 443)));

        // 缺端口就不能硬凑：调用方要整体回落默认集群
        let only_wss = serde_json::json!({ "host": "x", "wss_port": 443 });
        assert_eq!(
            pick_port(&only_wss, Mode::Ws),
            None,
            "没有 ws_port 就返回 None"
        );
        assert_eq!(pick_port(&only_wss, Mode::Tcp), None);
        // 端口写成 0 等于没有
        let zero = serde_json::json!({ "host": "x", "port": 0, "ws_port": 0, "wss_port": 0 });
        assert_eq!(pick_port(&zero, Mode::Wss), None);
    }

    /// 随机模式只能落在三种已知传输上，不能冒出别的端口
    #[test]
    fn random_mode_stays_within_known_ports() {
        let h = serde_json::json!({
            "host": "x", "port": 2243, "ws_port": 2244, "wss_port": 443
        });
        let mut seen_tcp = false;
        let mut seen_ws = false;
        let mut seen_wss = false;
        for _ in 0..200 {
            match pick_port(&h, Mode::Random).unwrap() {
                (Mode::Tcp, 2243) => seen_tcp = true,
                (Mode::Ws, 2244) => seen_ws = true,
                (Mode::Wss, 443) => seen_wss = true,
                other => panic!("随机模式给出了意外组合: {other:?}"),
            }
        }
        assert!(seen_tcp && seen_ws && seen_wss, "200 次应覆盖三种传输");
    }

    /// 兜底集群的端口与 C# DefaultServers 完全一致
    #[test]
    fn default_servers_match_csharp() {
        assert_eq!(DEFAULT_DM_HOST, "broadcastlv.chat.bilibili.com");
        assert_eq!(default_server(Mode::Tcp), (Mode::Tcp, 2243));
        assert_eq!(default_server(Mode::Ws), (Mode::Ws, 2244));
        assert_eq!(default_server(Mode::Wss), (Mode::Wss, 443));
        for _ in 0..100 {
            match default_server(Mode::Random) {
                (Mode::Tcp, 2243) | (Mode::Ws, 2244) | (Mode::Wss, 443) => {}
                other => panic!("随机兜底给出了意外组合: {other:?}"),
            }
        }
    }

    /// 联网探针：三种传输各连一次真实服务器，确认认证被接受。
    ///
    /// 不放进常规测试（要外网、要 B 站活着），手动跑：
    /// `cargo test --offline live_transport_probe -- --ignored --nocapture`
    ///
    /// 房间不必在播：认证只校验 token 与房间号，未开播也会回 code=0。
    #[test]
    #[ignore = "需要外网，手动执行"]
    fn live_transport_probe() {
        let c = crate::bili::client();
        let room_id: i64 = std::env::var("RS_PROBE_ROOM")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(26481217);
        // 用 RS_PROBE_FAMILY=Ipv6 可以复现「只允许 v6」时的行为
        let family = crate::ws::Family::from_cfg(
            &std::env::var("RS_PROBE_FAMILY").unwrap_or_else(|_| "Any".to_string()),
        );
        println!("地址族配置: {:?}", family);
        for mode in [Mode::Tcp, Mode::Ws, Mode::Wss, Mode::Random] {
            let r = DanmakuConn::connect_full(
                &c,
                &crate::bili::api_host(),
                room_id,
                "",
                crate::bili::UA,
                "",
                0,
                family,
                mode,
            );
            match r {
                Ok(mut conn) => {
                    let mut got = 0usize;
                    let mut err = String::new();
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < deadline {
                        if let Err(e) = conn.pump(Duration::from_millis(200), &mut |_| got += 1) {
                            err = e;
                            break;
                        }
                    }
                    println!(
                        "[{:?}] 连上 {}:{}（实际 {}），3 秒收包 {} 条，错误: {}",
                        mode,
                        conn.host,
                        conn.port,
                        conn.mode.as_str(),
                        got,
                        if err.is_empty() { "无" } else { &err }
                    );
                    conn.close();
                }
                Err(e) => println!("[{:?}] 连接失败: {e}", mode),
            }
        }
    }
}
