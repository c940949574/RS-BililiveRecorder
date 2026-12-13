//! Webhook 通知，对齐 `BililiveRecorder.Core\SimpleWebhook\BasicWebhookV1/V2`。
//!
//! - V1：每录完一个文件发一次 `RecordEndData`
//! - V2：录制会话与直播流生命周期，6 种 `EventType`，外面套一层 `EventWrapper`
//!
//! 发送全部走一条独立线程 + 队列：录制主循环绝不能因为对端慢而被拖住。
//! 每个 URL 最多试 3 次（间隔 1s、2s），全失败记一条警告就放弃，不无限重试。

use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// C# 里明确拒绝推送的域名，照抄——防止 webhook 被指向 B 站自家接口
const DISALLOWED: [&str; 17] = [
    "test.example.com",
    "baidu.com",
    "qq.com",
    "google.com",
    "b23.tv",
    "bilibili.com",
    "bilibili.cn",
    "bilibili.tv",
    "bilicomic.com",
    "bilicomics.com",
    "bilivideo.com",
    "bilivideo.cn",
    "biligame.com",
    "biligame.net",
    "biliapi.com",
    "biliapi.net",
    "hdslb.com",
];

fn parse_host(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = match authority.rsplit_once('@') {
        Some((_, h)) => h,
        None => authority,
    };
    let host = hostport.split(':').next()?.trim();
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// 与 C# `BasicWebhookV2.IsUrlAllowed` 一致：只放行 http(s)，且域名不以黑名单结尾
pub fn url_allowed(url: &str) -> bool {
    let Some(host) = parse_host(url.trim()) else {
        return false;
    };
    !DISALLOWED.iter().any(|d| host.ends_with(d))
}

fn split_urls(raw: &str) -> Vec<String> {
    raw.split(['\r', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// 生成一个 UUID v4 形态的字符串（小写，8-4-4-4-12）。够用就行，不追求密码学强度。
pub fn gen_guid() -> String {
    static CTR: AtomicU64 = AtomicU64::new(0);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let c = CTR.fetch_add(1, Ordering::Relaxed);
    let mut s = t ^ c.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut g = [0u8; 16];
    for b in g.iter_mut() {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        *b = (s & 0xFF) as u8;
    }
    g[6] = (g[6] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    let h: Vec<String> = g.iter().map(|b| format!("{:02x}", b)).collect();
    format!(
        "{}{}{}{}-{}{}-{}{}-{}{}-{}{}{}{}{}{}",
        h[0],
        h[1],
        h[2],
        h[3],
        h[4],
        h[5],
        h[6],
        h[7],
        h[8],
        h[9],
        h[10],
        h[11],
        h[12],
        h[13],
        h[14],
        h[15]
    )
}

/// 所有事件共用的房间状态字段（对应 C# `RecordEventArgsBase`）
#[derive(Clone)]
pub struct EventBase {
    pub room_id: i64,
    pub short_id: i64,
    pub name: String,
    pub title: String,
    pub area_parent: String,
    pub area_child: String,
    pub recording: bool,
    pub streaming: bool,
    pub danmaku_connected: bool,
}

impl EventBase {
    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("RoomId".into(), json!(self.room_id));
        m.insert("ShortId".into(), json!(self.short_id));
        m.insert("Name".into(), json!(self.name));
        m.insert("Title".into(), json!(self.title));
        m.insert("AreaNameParent".into(), json!(self.area_parent));
        m.insert("AreaNameChild".into(), json!(self.area_child));
        m.insert("Recording".into(), json!(self.recording));
        m.insert("Streaming".into(), json!(self.streaming));
        m.insert("DanmakuConnected".into(), json!(self.danmaku_connected));
        m
    }
}

struct Job {
    url: String,
    body: String,
    tag: &'static str,
}

/// 发送器。构造后即可 clone 使用（clone 只是复制 Sender 和 URL 列表）。
pub struct Webhook {
    tx: Option<Sender<Job>>,
    v1: Vec<String>,
    v2: Vec<String>,
}

impl Clone for Webhook {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            v1: self.v1.clone(),
            v2: self.v2.clone(),
        }
    }
}

impl Webhook {
    /// 两个 URL 列表都为空时不启线程。
    pub fn new(v1_raw: &str, v2_raw: &str, log: Arc<dyn Fn(String) + Send + Sync>) -> Self {
        let v1 = split_urls(v1_raw);
        let v2 = split_urls(v2_raw);
        if v1.is_empty() && v2.is_empty() {
            return Self { tx: None, v1, v2 };
        }
        let (tx, rx) = channel::<Job>();
        let spawned = std::thread::Builder::new()
            .name("webhook".to_string())
            .spawn(move || {
                let client = reqwest::blocking::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .user_agent(format!("BililiveRecorder/{}", env!("CARGO_PKG_VERSION")))
                    .build()
                    .or_else(|_| {
                        reqwest::blocking::Client::builder()
                            .timeout(Duration::from_secs(10))
                            .build()
                    });
                let client = match client {
                    Ok(c) => c,
                    Err(e) => {
                        log(format!("Webhook 客户端建不起来，通知全部停用: {}", e));
                        return;
                    }
                };
                for job in rx {
                    send_one(&client, &job, &log);
                }
            })
            .is_ok();
        Self {
            tx: if spawned { Some(tx) } else { None },
            v1,
            v2,
        }
    }

    pub fn v1_enabled(&self) -> bool {
        self.tx.is_some() && !self.v1.is_empty()
    }

    pub fn v2_enabled(&self) -> bool {
        self.tx.is_some() && !self.v2.is_empty()
    }

    /// (V1 地址数, V2 地址数)
    pub fn counts(&self) -> (usize, usize) {
        (self.v1.len(), self.v2.len())
    }

    /// V1：录完一个文件。字段对齐 `RecordEndData`。
    pub fn send_v1(
        &self,
        room_id: i64,
        name: &str,
        title: &str,
        relative_path: &str,
        file_size: u64,
        start: &str,
        end: &str,
    ) {
        if !self.v1_enabled() {
            return;
        }
        let body = json!({
            "EventRandomId": gen_guid(),
            "RoomId": room_id,
            "Name": name,
            "Title": title,
            "RelativePath": relative_path,
            "FileSize": file_size,
            "StartRecordTime": start,
            "EndRecordTime": end,
        })
        .to_string();
        for u in &self.v1 {
            self.push(u, &body, "V1");
        }
    }

    /// V2：套一层 `EventWrapper`。`event_type` 用 C# 枚举名（SessionStarted 等）。
    pub fn send_v2(&self, event_type: &str, data: Value) {
        if !self.v2_enabled() {
            return;
        }
        let body = json!({
            "EventType": event_type,
            "EventTimestamp": crate::dmlog::iso_now(),
            "EventId": gen_guid(),
            "EventData": data,
        })
        .to_string();
        for u in &self.v2 {
            self.push(u, &body, "V2");
        }
    }

    fn push(&self, url: &str, body: &str, tag: &'static str) {
        let Some(tx) = &self.tx else { return };
        if !url_allowed(url) {
            return;
        }
        let _ = tx.send(Job {
            url: url.to_string(),
            body: body.to_string(),
            tag,
        });
    }
}

fn send_one(
    client: &reqwest::blocking::Client,
    job: &Job,
    log: &Arc<dyn Fn(String) + Send + Sync>,
) {
    let mut last = String::new();
    for i in 0..3u64 {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(i));
        }
        match client
            .post(&job.url)
            .header("Content-Type", "application/json")
            .body(job.body.clone())
            .send()
        {
            Ok(r) if r.status().is_success() => return,
            Ok(r) => last = format!("HTTP {}", r.status()),
            Err(e) => last = e.to_string(),
        }
    }
    log(format!(
        "Webhook{} 发送到 {} 三次都失败（{}），已放弃",
        job.tag, job.url, last
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_bilibili_domains() {
        assert!(!url_allowed("https://api.bilibili.com/x"));
        assert!(!url_allowed("http://b23.tv/abc"));
        assert!(!url_allowed("ftp://example.org/hook"));
        assert!(!url_allowed("not a url"));
        assert!(url_allowed("http://127.0.0.1:9000/hook"));
        assert!(url_allowed("https://example.org/a/b?c=d"));
    }

    #[test]
    fn splits_multiline_urls() {
        let v = split_urls("http://a/x\r\n\r\n http://b/y \n");
        assert_eq!(v, vec!["http://a/x", "http://b/y"]);
    }

    #[test]
    fn guid_shape() {
        let g = gen_guid();
        assert_eq!(g.len(), 36);
        assert_eq!(g.as_bytes()[14], b'4');
        assert!(g.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
        assert_ne!(g, gen_guid());
    }
}
