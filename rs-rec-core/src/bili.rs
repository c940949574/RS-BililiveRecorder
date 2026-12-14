//! B 站直播接口 + 流的获取。
//!
//! 实测结论（2026-12-07 在本机验证）：
//! - `getRoomBaseInfo` 一次能查多个房间，带 uname/title/live_status，**不用 cookie**
//! - `getRoomPlayInfo` 直接给 qn=10000（原画）的 flv 地址，**不用 cookie、不用 wbi 签名**
//! - 拿到的地址用普通 GET 就能持续拉流，ffprobe 识别为 h264 + aac 的正常 flv
//!
//! 所以这一层没有想象中那么可怕，坑主要在断流重连和地址过期，不在鉴权。

use std::io::{Read, Write};
use std::net::ToSocketAddrs;
use std::path::Path;
use std::time::{Duration, Instant};

/// 出站地址族（`networkTransportAllowedAddressFamily` 的进程级快照）。
///
/// 放在进程级而不是塞进 `NetCfg`：client 是按需构造的，配置在运行时能改，
/// 每次解析都读一次最新值，改完立刻生效，不用重建 client。
static OUTBOUND_FAMILY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn set_outbound_family(f: crate::ws::Family) {
    OUTBOUND_FAMILY.store(f.code(), std::sync::atomic::Ordering::Relaxed);
}

pub fn outbound_family() -> crate::ws::Family {
    crate::ws::Family::from_code(OUTBOUND_FAMILY.load(std::sync::atomic::Ordering::Relaxed))
}

/// 把地址族限制搬到 getaddrinfo 之后：解析结果里只留符合的地址。
///
/// 和弹幕侧 `filter_addrs` 的关键差别是**不回落**：弹幕集群只有 v4，
/// 不回落等于弹幕永久连不上；而拉流 CDN 的名字通常双栈齐全，用户显式设了
/// Ipv4 就是要「宁可连不上也不走 v6」，回落会把这个意图直接抹掉。
struct FamilyResolver;

/// 解析结果按地址族挑选。**不回落**：挑不出就直接报错，
/// 否则用户设 Ipv4 时依然可能悄悄走 v6，等于配置没生效。
fn pick_family(
    all: Vec<std::net::SocketAddr>,
    fam: crate::ws::Family,
) -> Result<Vec<std::net::SocketAddr>, String> {
    if fam == crate::ws::Family::Any {
        return Ok(all);
    }
    let kept: Vec<_> = all.iter().copied().filter(|a| fam.accept(a)).collect();
    if kept.is_empty() {
        return Err(format!(
            "解析出 {} 个地址，但没有 {} 的（networkTransportAllowedAddressFamily={}）",
            all.len(),
            fam.name(),
            fam.name()
        ));
    }
    Ok(kept)
}

impl reqwest::dns::Resolve for FamilyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let fam = outbound_family();
        Box::pin(async move {
            // getaddrinfo 是阻塞的，丢到 blocking 池，别卡住 reactor
            let looked = tokio::task::spawn_blocking({
                let host = host.clone();
                move || {
                    (host.as_str(), 0u16)
                        .to_socket_addrs()
                        .map(|it| it.collect::<Vec<std::net::SocketAddr>>())
                }
            })
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;

            let kept = pick_family(looked, fam).map_err(
                |msg| -> Box<dyn std::error::Error + Send + Sync> {
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("{host} {msg}"),
                    ))
                },
            )?;
            Ok(Box::new(kept.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

pub(crate) const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Default)]
pub struct RoomBase {
    pub room_id: i64,
    pub uid: i64,
    pub title: String,
    pub uname: String,
    pub live_status: i64,
    pub area_name: String,
    pub parent_area_name: String,
    pub live_time: String,
    /// 直播间封面图 URL（getRoomBaseInfo 的 cover 字段），saveStreamCover 用
    pub cover: String,
}

#[derive(Debug, Clone)]
pub struct PlayUrl {
    pub url: String,
    pub qn: i64,
    pub format: String,
    pub codec: String,
    pub host: String,
    /// http_stream / http_hls —— 决定用 FLV 引擎还是 HLS 引擎
    pub protocol: String,
}

// ---------------------------------------------------------------------------
// 网络配置：C# 的 liveApiHost / timingApiTimeout / timingStreamConnect /
// networkTransportUseSystemProxy / networkTransportBindAddress 落到 reqwest 上
// ---------------------------------------------------------------------------

/// B 站 API 主机。`liveApiHost` 允许运行时改（自建反代），而拼 URL 的地方散在几个
/// 函数里，所以用一份进程级变量承载；读写都走锁，改完立即对所有线程生效。
static API_HOST: std::sync::OnceLock<std::sync::RwLock<String>> = std::sync::OnceLock::new();

const DEFAULT_API_HOST: &str = "https://api.live.bilibili.com";

pub fn set_api_host(host: &str) {
    let h = host.trim().trim_end_matches('/');
    let h = if h.is_empty() { DEFAULT_API_HOST } else { h };
    let lock = API_HOST.get_or_init(|| std::sync::RwLock::new(DEFAULT_API_HOST.to_string()));
    if let Ok(mut g) = lock.write() {
        *g = h.to_string();
    }
}

pub fn api_host() -> String {
    API_HOST
        .get_or_init(|| std::sync::RwLock::new(DEFAULT_API_HOST.to_string()))
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| DEFAULT_API_HOST.to_string())
}

/// 从 global 配置推导出的网络参数，字段与 C# 一一对应：
/// - `timingApiTimeout`(ms) → API 请求总超时，默认 10000
/// - `timingStreamConnect`(ms) → TCP 连接超时，默认 5000
/// - `networkTransportUseSystemProxy` → 是否走环境代理，默认 false
/// - `networkTransportBindAddress` → 出站绑定本地地址，默认空
#[derive(Debug, Clone)]
pub struct NetCfg {
    pub api_timeout: Duration,
    pub connect_timeout: Duration,
    pub use_system_proxy: bool,
    pub bind_address: Option<std::net::IpAddr>,
    /// `fe80::1%18` 里 `%` 后面那段。C# 的 `IPAddress.TryParse` 会把它变成
    /// `ScopeId`，而 `reqwest::local_address` 只收裸 `IpAddr`，传不到 socket 上。
    /// 保留下来是为了能如实告警，而不是像以前那样整串解析失败、静默当成没填。
    pub bind_zone: Option<String>,
}

impl Default for NetCfg {
    fn default() -> Self {
        Self {
            api_timeout: Duration::from_millis(10_000),
            connect_timeout: Duration::from_millis(5_000),
            use_system_proxy: false,
            bind_address: None,
            bind_zone: None,
        }
    }
}

/// 解析 `networkTransportBindAddress`：支持 `1.2.3.4`、`::1`、`fe80::1%18`、`fe80::1%Wi-Fi`。
///
/// 返回 `(地址, zone)`。zone 单独拿出来，因为绑定时用不上它——
/// 但至少不能因为多了个 `%18` 就把整条配置当空值丢掉。
pub fn parse_bind(s: &str) -> Option<(std::net::IpAddr, Option<String>)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((ip, zone)) = s.rsplit_once('%') {
        let ip: std::net::IpAddr = ip.trim().parse().ok()?;
        let zone = zone.trim();
        return Some((
            ip,
            if zone.is_empty() {
                None
            } else {
                Some(zone.to_string())
            },
        ));
    }
    s.parse().ok().map(|ip| (ip, None))
}

impl NetCfg {
    /// 超时统一按毫秒读，非法值（0 / 负数）回落到默认，上限 10 分钟
    pub fn from_store(store: &crate::config_api::ConfigStore) -> Self {
        let ms = |key: &str, def: u64| -> Duration {
            let v = store.i64_opt(key);
            Duration::from_millis(if v <= 0 {
                def
            } else {
                (v as u64).clamp(500, 600_000)
            })
        };
        let bind = store.str_opt("networkTransportBindAddress");
        let parsed = parse_bind(&bind);
        Self {
            api_timeout: ms("timingApiTimeout", 10_000),
            connect_timeout: ms("timingStreamConnect", 5_000),
            use_system_proxy: store.bool_opt("networkTransportUseSystemProxy"),
            bind_address: parsed.as_ref().map(|(ip, _)| *ip),
            bind_zone: parsed.and_then(|(_, z)| z),
        }
    }

    fn builder(&self) -> reqwest::blocking::ClientBuilder {
        let b = reqwest::blocking::Client::builder()
            .user_agent(UA)
            .connect_timeout(self.connect_timeout)
            // 地址族过滤下沉到解析层：URL / Host 头 / 302 跳转一律不用改，
            // 重定向到 CDN 新域名时会走同一个 resolver，自然还是同一套限制。
            .dns_resolver(std::sync::Arc::new(FamilyResolver));
        // C# 默认「不用系统代理」，而 reqwest 默认会读 HTTP(S)_PROXY 环境变量。
        // 所以 false 时必须显式 no_proxy，否则两边行为不一致。
        let b = if self.use_system_proxy {
            b
        } else {
            b.no_proxy()
        };
        match self.bind_address {
            Some(ip) => b.local_address(ip),
            None => b,
        }
    }

    /// 配置里带了 `%zone` 时，给出人能看懂的解释。
    /// zone 没法传给 `reqwest` 的 `local_address`，所以不能假装它生效了。
    pub fn bind_warning(&self) -> Option<String> {
        let zone = self.bind_zone.as_ref()?;
        let ip = self.bind_address?;
        Some(format!(
            "绑定地址 {}%{} 里的 zone 无法传给底层 socket（reqwest 只收裸 IP），已按 {} 绑定；链路本地地址多半会失败，建议改用不带 zone 的地址",
            ip, zone, ip
        ))
    }

    /// 调 API 用：总超时 = `timingApiTimeout`
    pub fn client(&self) -> reqwest::blocking::Client {
        self.builder()
            .timeout(self.api_timeout)
            .build()
            .expect("构造 HTTP client 失败")
    }

    /// 拉流用：timeout 是「读空闲」语义，由看门狗时长决定，与 timingApiTimeout 无关
    pub fn stream_client(&self, idle: Duration) -> reqwest::blocking::Client {
        self.builder()
            .timeout(idle)
            .build()
            .expect("构造 HTTP client 失败")
    }
}

/// 默认网络配置的 client（离线命令和测试用）
pub fn client() -> reqwest::blocking::Client {
    NetCfg::default().client()
}

/// 拉流专用 client：空闲多久没数据算断流，由 `timingWatchdogTimeout` 决定。
///
/// 这个 timeout 是「读空闲」语义——连着的流只要在持续吐数据就不会被砍，
/// 反过来流挂住不再吐字节时，到点就返回错误，交给上层重连。看门狗就是靠它实现的。
pub fn client_with_idle_timeout(idle: Duration) -> reqwest::blocking::Client {
    NetCfg::default().stream_client(idle)
}

/// reqwest 的错误只 Display 最外层，真正的病因（DNS 解析失败、地址族筛不出、
/// TLS 握手）全在 source 链里。用户看到「error sending request」根本没法排查。
fn err_chain(e: &reqwest::Error) -> String {
    let mut s = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(x) = src {
        s.push_str(" <- ");
        s.push_str(&x.to_string());
        src = std::error::Error::source(x);
    }
    s
}

fn get_json(c: &reqwest::blocking::Client, url: &str) -> Result<serde_json::Value, String> {
    let resp = c
        .get(url)
        .header("Referer", "https://live.bilibili.com/")
        .header("Origin", "https://live.bilibili.com")
        .send()
        .map_err(|e| format!("请求失败: {}", err_chain(&e)))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| format!("读响应失败: {e}"))?;
    if status.as_u16() == 412 {
        return Err("被风控拦了（HTTP 412）".to_string());
    }
    if !status.is_success() {
        return Err(format!("HTTP {status}: {}", truncate(&text, 200)));
    }
    serde_json::from_str(&text).map_err(|e| format!("JSON 解析失败: {e}: {}", truncate(&text, 200)))
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 批量查房间基本信息（主播名、标题、开播状态都在这里）
pub fn room_base_info(c: &reqwest::blocking::Client, ids: &[i64]) -> Result<Vec<RoomBase>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // 注意：这个接口不认逗号分隔（room_ids=1,2 会直接 -400），
    // 必须写成重复参数 room_ids=1&room_ids=2
    let list = ids
        .iter()
        .map(|i| format!("room_ids={}", i))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!(
        "{}/xlive/web-room/v1/index/getRoomBaseInfo?{}&req_biz=web_room_componet",
        api_host(),
        list
    );
    let v = get_json(c, &url)?;
    if v.get("code").and_then(|c| c.as_i64()) != Some(0) {
        return Err(format!(
            "code={} msg={}",
            v.get("code").unwrap_or(&serde_json::Value::Null),
            v.get("message").and_then(|m| m.as_str()).unwrap_or("")
        ));
    }
    let map = v
        .pointer("/data/by_room_ids")
        .and_then(|m| m.as_object())
        .ok_or("响应里没有 by_room_ids")?;

    let mut out = Vec::new();
    for (_, r) in map {
        out.push(RoomBase {
            room_id: r.get("room_id").and_then(|x| x.as_i64()).unwrap_or(0),
            uid: r.get("uid").and_then(|x| x.as_i64()).unwrap_or(0),
            title: r
                .get("title")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            uname: r
                .get("uname")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            live_status: r.get("live_status").and_then(|x| x.as_i64()).unwrap_or(0),
            area_name: r
                .get("area_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            parent_area_name: r
                .get("parent_area_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            live_time: r
                .get("live_time")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            cover: r
                .get("cover")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        });
    }
    Ok(out)
}

/// 把老房间号解析成 B 站真正在用的房间号。
///
/// `getRoomBaseInfo` 对 6 这种老号只返回 `by_room_ids["7734200"]`，
/// 压根没有 "6" 这个 key，所以拿配置里的号去比对永远匹配不上。
pub fn resolve_room_id(c: &reqwest::blocking::Client, room_id: i64) -> Result<i64, String> {
    let url = format!("{}/room/v1/Room/get_info?room_id={}", api_host(), room_id);
    let v = get_json(c, &url)?;
    if v.get("code").and_then(|c| c.as_i64()) != Some(0) {
        return Err(format!(
            "code={}",
            v.get("code").unwrap_or(&serde_json::Value::Null)
        ));
    }
    v.pointer("/data/room_id")
        .and_then(|x| x.as_i64())
        .filter(|x| *x > 0)
        .ok_or_else(|| "响应里没有 data.room_id".to_string())
}

/// 画质偏好里的编码类型，对应官方 `recordingQuality` 的 `avc` / `hevc` / `av1`。
/// 注意 AV1 在 B 站只有 HLS fMP4 档，没有 FLV，选它必然落到 HLS 录制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Avc,
    Hevc,
    Av1,
}

/// 一项画质偏好：编码 + qn，顺序即优先级。
#[derive(Debug, Clone, Copy)]
pub struct WantQn {
    pub codec: Codec,
    pub qn: i64,
}

/// 解析 `avc10000,hevc10000`（官方 `recordingQuality` 的格式）。
/// 认不出的项直接丢掉；顺序保持用户写的先后，即优先级。
pub fn parse_allowed_qn(spec: &str) -> Vec<WantQn> {
    let mut out = Vec::new();
    for item in spec.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let lower = item.to_ascii_lowercase();
        let (codec, digits) = if let Some(rest) = lower.strip_prefix("avc") {
            (Codec::Avc, rest)
        } else if let Some(rest) = lower.strip_prefix("hevc") {
            (Codec::Hevc, rest)
        } else if let Some(rest) = lower.strip_prefix("av1") {
            (Codec::Av1, rest)
        } else {
            continue;
        };
        if let Ok(qn) = digits.parse::<i64>() {
            out.push(WantQn { codec, qn });
        }
    }
    out
}

fn codec_matches(want: Codec, actual: &str) -> bool {
    match want {
        Codec::Avc => actual.eq_ignore_ascii_case("avc"),
        Codec::Hevc => actual.eq_ignore_ascii_case("hevc"),
        Codec::Av1 => actual.eq_ignore_ascii_case("av1"),
    }
}

/// 拿一个可下载的 flv 地址（`allowed` 为空时取清晰度最高的那份）
pub fn play_url(c: &reqwest::blocking::Client, room_id: i64) -> Result<Option<PlayUrl>, String> {
    play_url_with(c, room_id, &[])
}

/// 按用户给定的画质优先级取流。指定的档位一个都拿不到时，退回“最优”策略，
/// 因为死等某个画质等于不录。
pub fn play_url_with(
    c: &reqwest::blocking::Client,
    room_id: i64,
    allowed: &[WantQn],
) -> Result<Option<PlayUrl>, String> {
    // B 站会按线路/风控给不同清晰度，同一次单请求偶尔只给 qn=250（流畅）。
    // 多要几次，取清晰度最好的那份；命中用户指定画质就提前收工。
    let mut best: Option<(bool, i64, PlayUrl)> = None;
    let mut matched_wanted = false;
    let mut last_err: Option<String> = None;
    for attempt in 0..3u32 {
        match play_url_once(c, room_id, allowed) {
            Ok(Some((is_flv, qn, p))) => {
                let better = match &best {
                    None => true,
                    Some((bf, bq, _)) => (is_flv && !*bf) || (is_flv == *bf && qn > *bq),
                };
                if better {
                    best = Some((is_flv, qn, p));
                }
                if !allowed.is_empty() {
                    // 命中的就是用户要的第一档，不必再折腾
                    if allowed.first().is_some_and(|w| {
                        qn == w.qn
                            && codec_matches(
                                w.codec,
                                best.as_ref().map(|b| b.2.codec.as_str()).unwrap_or(""),
                            )
                    }) {
                        matched_wanted = true;
                        break;
                    }
                } else if qn >= 10000 {
                    break;
                }
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
            }
            Ok(None) => return Ok(None),
            Err(e) => last_err = Some(e),
        }
    }
    if let Some((_, _, p)) = best {
        return Ok(Some(p));
    }
    let _ = matched_wanted;
    match last_err {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

/// 单次请求，返回 (是否 FLV, 清晰度 qn, 播放地址)。
/// 有画质偏好时按用户顺序取第一档命中的；否则取“FLV 优先、qn 最高”。
fn play_url_once(
    c: &reqwest::blocking::Client,
    room_id: i64,
    allowed: &[WantQn],
) -> Result<Option<(bool, i64, PlayUrl)>, String> {
    let url = format!(
        "{}/xlive/web-room/v2/index/getRoomPlayInfo?room_id={}&protocol=0,1&format=0,1,2&codec=0,1,2&qn=10000&platform=web&ptype=8&dolby=5&panorama=1",
        api_host(),
        room_id
    );
    let v = get_json(c, &url)?;
    let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
    if code != 0 {
        return Err(format!(
            "code={} msg={}",
            code,
            v.get("message").and_then(|m| m.as_str()).unwrap_or("")
        ));
    }
    // live_status != 1 就是没开播，不算错误
    let live = v
        .pointer("/data/live_status")
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    if live != 1 {
        return Ok(None);
    }

    let streams = match v
        .pointer("/data/playurl_info/playurl/stream")
        .and_then(|s| s.as_array())
    {
        Some(s) => s,
        None => return Ok(None),
    };

    // FLV 优先于 HLS（同连接分段更成熟），但清晰度优先于协议：
    // 只有 HLS 给 10000、FLV 只给 250 时，宁可录 HLS。
    // 先把所有候选收齐，再交给 pick() 决定——因为“用户要哪一档”只有到齐了才知道。
    let mut cands: Vec<(bool, i64, PlayUrl)> = Vec::new();
    for s in streams {
        let proto = s
            .get("protocol_name")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let is_flv = proto == "http_stream";
        let is_hls = proto == "http_hls";
        if !is_flv && !is_hls {
            continue;
        }
        let Some(formats) = s.get("format").and_then(|f| f.as_array()) else {
            continue;
        };
        for f in formats {
            let fmt_name = f.get("format_name").and_then(|x| x.as_str()).unwrap_or("");
            if is_flv && fmt_name != "flv" {
                continue;
            }
            // HLS 引擎只做 fMP4：ts 分片没有 EXT-X-MAP，硬走会直接报错。
            // 所以这里只认 fmp4，选了 ts 等于白选。
            if is_hls && fmt_name != "fmp4" {
                continue;
            }
            let Some(codecs) = f.get("codec").and_then(|c| c.as_array()) else {
                continue;
            };
            for cd in codecs {
                let Some(info) = cd
                    .get("url_info")
                    .and_then(|u| u.as_array())
                    .and_then(|a| a.first())
                else {
                    continue;
                };
                let host = info.get("host").and_then(|x| x.as_str()).unwrap_or("");
                let base = cd.get("base_url").and_then(|x| x.as_str()).unwrap_or("");
                if host.is_empty() || base.is_empty() {
                    continue;
                }
                let extra = info
                    .get("extra")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                // base_url 自己可能已经带 ?，别拼出两个问号
                let sep = if base.contains('?') { "&" } else { "?" };
                let full = if extra.is_empty() {
                    format!("{host}{base}")
                } else {
                    format!("{host}{base}{sep}{extra}")
                };
                let qn = cd.get("current_qn").and_then(|x| x.as_i64()).unwrap_or(0);
                cands.push((
                    is_flv,
                    qn,
                    PlayUrl {
                        url: full,
                        qn,
                        format: fmt_name.to_string(),
                        codec: cd
                            .get("codec_name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        host: host.to_string(),
                        protocol: proto.to_string(),
                    },
                ));
            }
        }
    }
    Ok(pick(cands, allowed))
}

/// 在候选里挑一个：有偏好就按偏好顺序找第一档，没有就“FLV 优先、qn 最高”。
fn pick(cands: Vec<(bool, i64, PlayUrl)>, allowed: &[WantQn]) -> Option<(bool, i64, PlayUrl)> {
    if cands.is_empty() {
        return None;
    }
    if !allowed.is_empty() {
        for w in allowed {
            let mut hit: Option<usize> = None;
            for (i, (is_flv, qn, p)) in cands.iter().enumerate() {
                if *qn != w.qn || !codec_matches(w.codec, &p.codec) {
                    continue;
                }
                hit = match hit {
                    None => Some(i),
                    // 同一档里 FLV 优先于 HLS
                    Some(j) => {
                        if *is_flv && cands[j].2.protocol != "http_stream" {
                            Some(i)
                        } else {
                            Some(j)
                        }
                    }
                };
            }
            if let Some(i) = hit {
                return Some(cands[i].clone());
            }
        }
    }
    let mut best = 0usize;
    for i in 1..cands.len() {
        let (is_flv, qn, _) = &cands[i];
        let (bf, bq, _) = &cands[best];
        if (*is_flv && !*bf) || (is_flv == bf && qn > bq) {
            best = i;
        }
    }
    Some(cands[best].clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// 流自己断了（要重连）
    StreamEnd,
    /// 到了分段点，主动收尾（要立刻开下一段，不等待）
    SegmentDone,
    /// 用户点了停止
    Stopped,
}

/// 把流写进文件，最多写 `max_secs` 秒（None = 一直写直到断流或 stop 置位）
pub fn download_to_file(
    c: &reqwest::blocking::Client,
    url: &str,
    out: &Path,
    max_secs: Option<f64>,
    stop: &std::sync::atomic::AtomicBool,
    mut on_chunk: impl FnMut(u64),
) -> Result<(u64, StopReason), String> {
    let mut resp = c
        .get(url)
        .header("Referer", "https://live.bilibili.com/")
        .header("Origin", "https://live.bilibili.com")
        .send()
        .map_err(|e| format!("连流失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("流地址返回 HTTP {}", resp.status()));
    }

    if let Some(dir) = out.parent() {
        let _ = std::fs::create_dir_all(dir);
    }

    // 先验一眼是不是真 FLV。新房间（只给 HLS fMP4 的那种）这个地址会直接吐 m3u8 文本，
    // 不加校验就会写出一堆几百字节的假 .flv，事后才发现录了个寂寞。
    let mut head = [0u8; 3];
    let mut got = 0usize;
    while got < 3 {
        match resp.read(&mut head[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) => return Err(format!("读流开头失败: {e}")),
        }
    }
    if got < 3 || &head != b"FLV" {
        return Err(format!(
            "不是 FLV 流（开头 {:02X?}），这个房间可能只提供 HLS fMP4",
            &head[..got]
        ));
    }

    let mut file = std::fs::File::create(out).map_err(|e| format!("建文件失败: {e}"))?;
    file.write_all(&head)
        .map_err(|e| format!("写盘失败: {e}"))?;
    let mut buf = vec![0u8; 64 * 1024];
    let start = Instant::now();
    let mut total: u64 = 3;

    let reason = loop {
        // 每个 chunk 都看一眼要不要停，点了停止就该马上停，不能等断流
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break StopReason::Stopped;
        }
        if let Some(limit) = max_secs {
            if start.elapsed().as_secs_f64() > limit {
                break StopReason::SegmentDone;
            }
        }
        match resp.read(&mut buf) {
            Ok(0) => break StopReason::StreamEnd,
            Ok(n) => {
                file.write_all(&buf[..n])
                    .map_err(|e| format!("写盘失败: {e}"))?;
                total += n as u64;
                on_chunk(total);
            }
            Err(e) => {
                if total == 0 {
                    return Err(format!("读流出错: {e}"));
                }
                break StopReason::StreamEnd;
            }
        }
    };
    let _ = file.flush();
    Ok((total, reason))
}

#[cfg(test)]
mod net_tests {
    use super::*;
    use serde_json::json;

    /// 网络四键必须真的被读进 NetCfg：默认值对齐 C# V3，覆盖值优先
    #[test]
    fn net_cfg_reads_network_keys() {
        let mut s = crate::config_api::ConfigStore::new();

        let d = NetCfg::from_store(&s);
        assert_eq!(
            d.api_timeout,
            Duration::from_millis(10_000),
            "timingApiTimeout 默认 10s"
        );
        assert_eq!(
            d.connect_timeout,
            Duration::from_millis(5_000),
            "timingStreamConnect 默认 5s"
        );
        assert!(!d.use_system_proxy, "C# 默认不用系统代理");
        assert!(d.bind_address.is_none());

        s.patch(&json!({
            "optionalTimingApiTimeout": { "hasValue": true, "value": 3000 },
            "optionalTimingStreamConnect": { "hasValue": true, "value": 1500 },
            "optionalNetworkTransportUseSystemProxy": { "hasValue": true, "value": true },
            "optionalNetworkTransportBindAddress": { "hasValue": true, "value": "127.0.0.1" }
        }));
        let o = NetCfg::from_store(&s);
        assert_eq!(o.api_timeout, Duration::from_millis(3000));
        assert_eq!(o.connect_timeout, Duration::from_millis(1500));
        assert!(o.use_system_proxy);
        assert_eq!(
            o.bind_address.map(|ip| ip.to_string()).as_deref(),
            Some("127.0.0.1")
        );
    }

    /// 非法值不能把进程带进「0 秒超时」的死路
    #[test]
    fn net_cfg_clamps_bad_values() {
        let mut s = crate::config_api::ConfigStore::new();
        s.patch(&json!({
            "optionalTimingApiTimeout": { "hasValue": true, "value": 0 },
            "optionalTimingStreamConnect": { "hasValue": true, "value": -5 }
        }));
        let c = NetCfg::from_store(&s);
        assert_eq!(
            c.api_timeout,
            Duration::from_millis(10_000),
            "0 应回落到默认"
        );
        assert_eq!(
            c.connect_timeout,
            Duration::from_millis(5_000),
            "负数应回落到默认"
        );
    }

    /// liveApiHost 是进程级变量，空串要回落到官方主机
    #[test]
    fn api_host_switches_and_falls_back() {
        set_api_host("https://mirror.example.com/");
        assert_eq!(api_host(), "https://mirror.example.com", "尾部斜杠要削掉");
        set_api_host("   ");
        assert_eq!(api_host(), "https://api.live.bilibili.com", "空值回落官方");
    }
}

#[cfg(test)]
mod qn_tests {
    use super::*;

    fn mk(qn: i64, codec: &str, flv: bool) -> (bool, i64, PlayUrl) {
        (
            flv,
            qn,
            PlayUrl {
                url: format!("http://x/{codec}/{qn}"),
                qn,
                format: if flv { "flv".into() } else { "fmp4".into() },
                codec: codec.to_string(),
                host: "http://x".into(),
                protocol: if flv {
                    "http_stream".into()
                } else {
                    "http_hls".into()
                },
            },
        )
    }

    #[test]
    fn parse_official_default() {
        let v = parse_allowed_qn("avc10000,hevc10000");
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].codec, Codec::Avc);
        assert_eq!(v[0].qn, 10000);
        assert_eq!(v[1].codec, Codec::Hevc);
        assert_eq!(v[1].qn, 10000);
    }

    #[test]
    fn parse_tolerates_case_space_and_garbage() {
        let v = parse_allowed_qn(" AVC400 , hevc80 ,, ggg10000 , avcabc ");
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].qn, 400);
        assert_eq!(v[1].codec, Codec::Hevc);
        assert_eq!(v[1].qn, 80);
    }

    #[test]
    fn empty_spec_yields_no_preference() {
        assert!(parse_allowed_qn("").is_empty());
        assert!(parse_allowed_qn("   ").is_empty());
    }

    #[test]
    fn preference_wins_over_higher_qn() {
        // 用户要 400，即便有 10000 也应该给 400
        let cands = vec![mk(10000, "avc", true), mk(400, "avc", true)];
        let got = pick(cands, &parse_allowed_qn("avc400")).unwrap();
        assert_eq!(got.1, 400);
    }

    #[test]
    fn preference_follows_user_order_across_codecs() {
        // 写成 hevc 优先就该给 hevc，哪怕 avc 排在前
        let cands = vec![mk(10000, "avc", true), mk(10000, "hevc", true)];
        let got = pick(cands, &parse_allowed_qn("hevc10000,avc10000")).unwrap();
        assert_eq!(got.2.codec, "hevc");
    }

    #[test]
    fn flv_preferred_within_same_tier() {
        let cands = vec![mk(10000, "avc", false), mk(10000, "avc", true)];
        let got = pick(cands, &parse_allowed_qn("avc10000")).unwrap();
        assert!(got.0, "同档应该优先 FLV");
    }

    #[test]
    fn falls_back_to_best_when_preference_missing() {
        // 用户要 10000，但只给到 250 —— 不能空手而归
        let cands = vec![mk(250, "avc", true), mk(150, "avc", true)];
        let got = pick(cands, &parse_allowed_qn("avc10000")).unwrap();
        assert_eq!(got.1, 250);
    }

    #[test]
    fn no_preference_keeps_original_strategy() {
        // 无配置时行为要和改动前一致：FLV 优先，其次 qn 高
        let cands = vec![mk(10000, "avc", false), mk(400, "avc", true)];
        let got = pick(cands, &[]).unwrap();
        assert!(got.0, "FLV 应优先于 HLS");
        assert_eq!(got.1, 400);
    }

    #[test]
    fn empty_candidates() {
        assert!(pick(Vec::new(), &[]).is_none());
        assert!(pick(Vec::new(), &parse_allowed_qn("avc10000")).is_none());
    }
}

#[cfg(test)]
mod family_tests {
    use super::*;
    use crate::ws::Family;
    use std::net::SocketAddr;

    fn v4(n: u8) -> SocketAddr {
        SocketAddr::from(([1, 2, 3, n], 443))
    }

    fn v6(n: u8) -> SocketAddr {
        format!("[240e:978:90d:1000::{n:x}]:443").parse().unwrap()
    }

    /// 拉流侧与弹幕侧的关键差别：筛不出地址时**不回落**，直接报错。
    /// 一旦回落，用户设 Ipv4 依然会悄悄走 v6，配置就等于没有。
    #[test]
    fn outbound_family_never_falls_back() {
        assert_eq!(
            pick_family(vec![v4(1), v6(2)], Family::Any).unwrap().len(),
            2
        );

        // v4 排在前面也不许混进去
        assert_eq!(
            pick_family(vec![v4(1), v6(2)], Family::Ipv6).unwrap(),
            vec![v6(2)]
        );
        assert_eq!(
            pick_family(vec![v6(2), v4(1)], Family::Ipv4).unwrap(),
            vec![v4(1)]
        );

        let e = pick_family(vec![v4(1)], Family::Ipv6).unwrap_err();
        assert!(e.contains("没有 Ipv6"), "错误要说明原因，实际: {e}");

        let e = pick_family(vec![v6(2)], Family::Ipv4).unwrap_err();
        assert!(e.contains("没有 Ipv4"), "实际: {e}");
    }

    /// 联网探针：确认 dns_resolver 钩子真的接上了、三种设置都能拿到响应。
    /// `cargo test --offline live_family_resolver_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_family_resolver_probe() {
        for f in [Family::Any, Family::Ipv4, Family::Ipv6] {
            set_outbound_family(f);
            let c = NetCfg::default().client();
            let started = std::time::Instant::now();
            let r = c
                .get("https://api.live.bilibili.com/room/v1/Room/get_info?room_id=26815357")
                .send();
            let ms = started.elapsed().as_millis();
            match r {
                Ok(resp) => println!("[{:?}] {} 用时 {} ms", f, resp.status(), ms),
                Err(e) => {
                    print!("[{:?}] 失败（{} ms）: {}", f, ms, e);
                    let mut src = std::error::Error::source(&e);
                    while let Some(s) = src {
                        print!(" <- {}", s);
                        src = std::error::Error::source(s);
                    }
                    println!();
                }
            }
        }
        set_outbound_family(Family::Any);
    }
}

/// 绑定地址解析：`%zone` 不能把整条配置拖垮
#[cfg(test)]
mod bind_tests {
    use super::*;
    use std::net::IpAddr;

    #[test]
    fn parses_plain_and_zoned_addresses() {
        assert_eq!(parse_bind(""), None, "空串就是不绑定");
        assert_eq!(parse_bind("   "), None);
        assert_eq!(
            parse_bind("127.0.0.1"),
            Some(("127.0.0.1".parse::<IpAddr>().unwrap(), None))
        );
        assert_eq!(
            parse_bind("::1"),
            Some(("::1".parse::<IpAddr>().unwrap(), None))
        );

        // 链路本地 + scope id：C# 的 IPAddress.TryParse 认这个，不能直接判非法
        let (ip, zone) = parse_bind("fe80::1%18").expect("带 %zone 也必须解析成功");
        assert_eq!(ip, "fe80::1".parse::<IpAddr>().unwrap());
        assert_eq!(zone.as_deref(), Some("18"));

        // 有的系统填的是网卡名
        let (_, zone) = parse_bind("fe80::1%Wi-Fi").expect("网卡名写法也要认");
        assert_eq!(zone.as_deref(), Some("Wi-Fi"));

        // 垃圾输入仍然当没填，只是不再牵连正常写法
        assert_eq!(parse_bind("不是地址"), None);
        assert_eq!(
            parse_bind("fe80::1%"),
            Some(("fe80::1".parse::<IpAddr>().unwrap(), None))
        );
    }

    /// 带 zone 时必须留下一条告警，否则就是「看着生效其实没生效」
    #[test]
    fn zone_produces_a_warning() {
        let mut cfg = NetCfg::default();
        assert!(cfg.bind_warning().is_none(), "没填地址不该告警");

        cfg.bind_address = Some("fe80::1".parse().unwrap());
        assert!(cfg.bind_warning().is_none(), "没有 zone 不该告警");

        cfg.bind_zone = Some("18".to_string());
        let w = cfg.bind_warning().expect("带 zone 必须告警");
        assert!(w.contains("fe80::1%18"), "告警里要能看出原配置: {w}");
    }
}

#[cfg(test)]
mod watchdog_tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::time::Instant;

    /// 起一个「发了响应头和一小块 body 就装死」的服务，模拟直播流卡住不吐数据。
    /// 用 chunked：先给一个完整 chunk，之后既不结束也不发新 chunk，
    /// 正好对应「连接还在、数据不来」这种最常见的卡流形态。
    fn stalled_stream(hold: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                use std::io::{Read as _, Write as _};
                // 必须先把请求头读干净再写响应：不读就直接写，hyper 在 CI 上
                // 会判成 UnexpectedMessage 并立刻取消请求，测试就变成在测协议而不是看门狗。
                let mut buf = [0u8; 512];
                let mut head = Vec::new();
                loop {
                    match s.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            head.extend_from_slice(&buf[..n]);
                            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                            if head.len() > 8192 {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let body = [0u8; 32];
                let mut wire = Vec::new();
                wire.extend_from_slice(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                );
                wire.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
                wire.extend_from_slice(&body);
                wire.extend_from_slice(b"\r\n");
                let _ = s.write_all(&wire);
                let _ = s.flush();
                // 之后一个字节都不发，也不发结束块
                std::thread::sleep(hold);
            }
        });
        format!("http://{}/live.flv", addr)
    }

    #[test]
    fn idle_timeout_breaks_a_stalled_stream() {
        let url = stalled_stream(Duration::from_secs(12));
        // 1.5s 而不是 700ms：cargo test 默认多线程并行，本机回环的建连+读头
        // 在满负载时偶尔会被挤出几百毫秒，阈值太紧会偶发误报成「看门狗失效」。
        let c = client_with_idle_timeout(Duration::from_millis(1500));
        let t0 = Instant::now();

        let mut resp = c.get(&url).send().expect("响应头应该能拿到");
        let mut buf = [0u8; 4096];
        let mut err = None;
        for _ in 0..64 {
            match resp.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }

        let waited = t0.elapsed();
        assert!(
            err.is_some(),
            "流挂住不吐数据却没报错（读了 {:.2}s）——看门狗没生效",
            waited.as_secs_f64()
        );
        assert!(
            waited < Duration::from_secs(6),
            "应该在 1.5 秒左右就断开，实际 {:?}",
            waited
        );
    }
}
