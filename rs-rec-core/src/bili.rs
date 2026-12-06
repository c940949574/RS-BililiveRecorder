//! B 站直播接口 + 流的获取。
//!
//! 实测结论（2026-12-07 在本机验证）：
//! - `getRoomBaseInfo` 一次能查多个房间，带 uname/title/live_status，**不用 cookie**
//! - `getRoomPlayInfo` 直接给 qn=10000（原画）的 flv 地址，**不用 cookie、不用 wbi 签名**
//! - 拿到的地址用普通 GET 就能持续拉流，ffprobe 识别为 h264 + aac 的正常 flv
//!
//! 所以这一层没有想象中那么可怕，坑主要在断流重连和地址过期，不在鉴权。

use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};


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

pub fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(UA)
        // 拉流时如果 20 秒一个字节都没有，就当断了
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(8))
        .build()
        .expect("构造 HTTP client 失败")
}

fn get_json(c: &reqwest::blocking::Client, url: &str) -> Result<serde_json::Value, String> {
    let resp = c
        .get(url)
        .header("Referer", "https://live.bilibili.com/")
        .header("Origin", "https://live.bilibili.com")
        .send()
        .map_err(|e| format!("请求失败: {e}"))?;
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
        "https://api.live.bilibili.com/xlive/web-room/v1/index/getRoomBaseInfo?{}&req_biz=web_room_componet",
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
            title: r.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            uname: r.get("uname").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            live_status: r.get("live_status").and_then(|x| x.as_i64()).unwrap_or(0),
            area_name: r.get("area_name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            parent_area_name: r.get("parent_area_name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            live_time: r.get("live_time").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        });
    }
    Ok(out)
}

/// 把老房间号解析成 B 站真正在用的房间号。
///
/// `getRoomBaseInfo` 对 6 这种老号只返回 `by_room_ids["7734200"]`，
/// 压根没有 "6" 这个 key，所以拿配置里的号去比对永远匹配不上。
pub fn resolve_room_id(c: &reqwest::blocking::Client, room_id: i64) -> Result<i64, String> {
    let url = format!(
        "https://api.live.bilibili.com/room/v1/Room/get_info?room_id={}",
        room_id
    );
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

/// 拿一个可下载的 flv 地址（原画优先）
pub fn play_url(c: &reqwest::blocking::Client, room_id: i64) -> Result<Option<PlayUrl>, String> {
    // B 站会按线路/风控给不同清晰度，同一次单请求偶尔只给 qn=250（流畅）。
    // 多要几次，取清晰度最好的那份；已经是原画就提前收工。
    let mut best: Option<(bool, i64, PlayUrl)> = None;
    let mut last_err: Option<String> = None;
    for attempt in 0..3u32 {
        match play_url_once(c, room_id) {
            Ok(Some((is_flv, qn, p))) => {
                let better = match &best {
                    None => true,
                    Some((bf, bq, _)) => (is_flv && !*bf) || (is_flv == *bf && qn > *bq),
                };
                if better {
                    best = Some((is_flv, qn, p));
                }
                if qn >= 10000 {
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
    match last_err {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

/// 单次请求，返回 (是否 FLV, 清晰度 qn, 播放地址)。在所有候选里挑 qn 最高的。
fn play_url_once(
    c: &reqwest::blocking::Client,
    room_id: i64,
) -> Result<Option<(bool, i64, PlayUrl)>, String> {
    let url = format!(
        "https://api.live.bilibili.com/xlive/web-room/v2/index/getRoomPlayInfo?room_id={}&protocol=0,1&format=0,1,2&codec=0,1&qn=10000&platform=web&ptype=8&dolby=5&panorama=1",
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
    let live = v.pointer("/data/live_status").and_then(|x| x.as_i64()).unwrap_or(0);
    if live != 1 {
        return Ok(None);
    }

    let streams = match v.pointer("/data/playurl_info/playurl/stream").and_then(|s| s.as_array()) {
        Some(s) => s,
        None => return Ok(None),
    };

    // FLV 优先于 HLS（同连接分段更成熟），但清晰度优先于协议：
    // 只有 HLS 给 10000、FLV 只给 250 时，宁可录 HLS。
    let mut best: Option<(bool, i64, PlayUrl)> = None;
    for s in streams {
        let proto = s.get("protocol_name").and_then(|x| x.as_str()).unwrap_or("");
        let is_flv = proto == "http_stream";
        let is_hls = proto == "http_hls";
        if !is_flv && !is_hls {
            continue;
        }
        let Some(formats) = s.get("format").and_then(|f| f.as_array()) else { continue };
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
            let Some(codecs) = f.get("codec").and_then(|c| c.as_array()) else { continue };
            for cd in codecs {
                let Some(info) = cd.get("url_info").and_then(|u| u.as_array()).and_then(|a| a.first())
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
                let better = match &best {
                    None => true,
                    Some((bf, bq, _)) => (is_flv && !*bf) || (is_flv == *bf && qn > *bq),
                };
                if better {
                    best = Some((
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
    }
    Ok(best)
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
                file.write_all(&buf[..n]).map_err(|e| format!("写盘失败: {e}"))?;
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
