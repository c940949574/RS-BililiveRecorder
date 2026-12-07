//! 弹幕 XML 写入。
//!
//! 输出格式与 C# 版 `BasicDanmakuWriter` 逐项对齐：同一个根元素 `<i>`、
//! 同一套子元素（`d` / `sc` / `gift` / `guard`）、同样的属性名与顺序，
//! 连内嵌的 XSL 样式都原样搬过来（`dmlog_style.xsl`，浏览器直接打开可读）。
//!
//! 为什么必须对齐：这文件后续会被 BililiveRecorder 的工具箱（弹幕合并、
//! 弹幕时间轴对齐）和一堆第三方播放器读取，格式差一点就解析不出来。

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 内嵌样式，从 C# 源码 `BasicDanmakuWriter.cs` 原样提取。
const STYLE: &str = include_str!("dmlog_style.xsl");

#[derive(Debug, Clone, Default)]
pub struct RoomMeta {
    pub room_id: i64,
    pub short_id: i64,
    pub name: String,
    pub title: String,
    pub area_parent: String,
    pub area_child: String,
    pub version: String,
}

/// XML 里不能出现的字符（C# 版用正则过滤的那些）。
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // 控制字符与 BOM 之类会让 XML 解析器直接报错
            c if (c as u32) < 0x20 && c != '\n' && c != '\r' && c != '\t' => {}
            '\u{7f}'..='\u{9f}' => {}
            '\u{feff}' | '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

fn attr(s: &str) -> String {
    esc(s)
}

/// 当前 Unix 秒
pub(crate) fn now_unix() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 简易本地时间格式化成 C# `"O"` 的样子：2026-12-07T02:30:00.0000000+08:00
pub(crate) fn iso_now() -> String {
    iso_from_unix(now_unix())
}

/// 指定 Unix 秒 → 东八区 ISO 串
pub(crate) fn iso_from_unix(secs: i64) -> String {
    // 固定东八区：目标用户与 B 站都在这，没有夏令时
    let local = secs + 8 * 3600;
    let days = local.div_euclid(86400);
    let tod = local.rem_euclid(86400);
    let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.0000000+08:00")
}

/// 1970-01-01 起的天数 → (年, 月, 日)，Howard Hinnant 的算法
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 解析出来的一条可写事件。
#[derive(Debug, Clone)]
pub enum Event {
    Dm {
        text: String,
        uname: String,
        uid: i64,
        mode: i64,
        size: i64,
        color: i64,
        st: i64,
        guard: i64,
    },
    Sc {
        text: String,
        uname: String,
        uid: i64,
        price: f64,
        keep: i64,
    },
    Gift {
        uname: String,
        uid: i64,
        gift_name: String,
        count: i64,
    },
    Guard {
        uname: String,
        uid: i64,
        level: i64,
        count: i64,
    },
}

/// 取原始 JSON 里该放进 `raw` 属性的那段。
/// 弹幕放 `info` 数组，SC / 礼物 / 上舰放 `data` 对象——和官方 BasicDanmakuWriter 的分法一致。
fn raw_payload(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let part = v.get("info").or_else(|| v.get("data"))?;
    serde_json::to_string(part).ok()
}

/// 一条 JSON 可能拆出多条事件：`SEND_GIFT_V2` 的 protobuf 里允许一次带多件礼物
/// （盲盒批量结果就是这种），官方 C# 也是每件写一个 `<gift>` 元素。
pub fn parse_events(json: &str) -> Vec<Event> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let cmd_raw = match v.get("cmd").and_then(|x| x.as_str()) {
        Some(c) => c,
        None => return Vec::new(),
    };
    if cmd_raw.split(':').next().unwrap_or(cmd_raw) == "SEND_GIFT_V2" {
        return parse_gift_v2(&v);
    }
    parse_event(json).into_iter().collect()
}

/// 极简 protobuf 游标：只会 varint / length-delimited / skip，够读 SEND_GIFT_V2。
struct Pb<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Pb<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, i: 0 }
    }

    fn done(&self) -> bool {
        self.i >= self.b.len()
    }

    fn varint(&mut self) -> Option<u64> {
        let mut r = 0u64;
        let mut s = 0u32;
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            r |= ((c & 0x7f) as u64) << s;
            if c & 0x80 == 0 {
                return Some(r);
            }
            s += 7;
            if s >= 64 {
                return None;
            }
        }
    }

    fn tag(&mut self) -> Option<(u64, u64)> {
        let k = self.varint()?;
        Some((k >> 3, k & 7))
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let l = self.varint()? as usize;
        let end = self.i.checked_add(l)?;
        if end > self.b.len() {
            return None;
        }
        let d = &self.b[self.i..end];
        self.i = end;
        Some(d)
    }

    fn str(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }

    fn skip(&mut self, wt: u64) -> Option<()> {
        match wt {
            0 => self.varint().map(|_| ()),
            1 => {
                self.i = self.i.checked_add(8)?;
                (self.i <= self.b.len()).then_some(())
            }
            2 => self.bytes().map(|_| ()),
            5 => {
                self.i = self.i.checked_add(4)?;
                (self.i <= self.b.len()).then_some(())
            }
            _ => None,
        }
    }
}

/// 抽 `data.pb`，按官方 `SendGiftV2Broadcast` 的字段号解：
/// 广播 #1 uid / #2 uname / #10 礼物项 / #11 switch；礼物项 #2 名称 / #3 数量。
/// `switch` 不为 true 的整条丢弃——官方 C# 与网页端都是这么做的（否则会把
/// 不该当礼物显示的广播也写进弹幕文件）。
fn parse_gift_v2(v: &serde_json::Value) -> Vec<Event> {
    use base64::Engine as _;
    let pb = v
        .get("data")
        .and_then(|d| d.get("pb"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let raw = match base64::engine::general_purpose::STANDARD.decode(pb) {
        Ok(b) => b,
        Err(_) => return Vec::new(),
    };

    let mut r = Pb::new(&raw);
    let mut uid: i64 = 0;
    let mut uname = String::new();
    let mut switch = false;
    let mut gifts: Vec<(String, i64)> = Vec::new();

    while !r.done() {
        let Some((f, wt)) = r.tag() else { break };
        match (f, wt) {
            (1, 0) => uid = r.varint().unwrap_or(0) as i64,
            (2, 2) => uname = r.str().unwrap_or_default(),
            (11, 0) => switch = r.varint().unwrap_or(0) != 0,
            (10, 2) => {
                let sub = r.bytes().unwrap_or(&[]);
                let mut g = Pb::new(sub);
                let mut name = String::new();
                let mut num: i64 = 0;
                while !g.done() {
                    let Some((gf, gwt)) = g.tag() else { break };
                    match (gf, gwt) {
                        (2, 2) => name = g.str().unwrap_or_default(),
                        (3, 0) => num = g.varint().unwrap_or(0) as i64,
                        _ => {
                            if g.skip(gwt).is_none() {
                                break;
                            }
                        }
                    }
                }
                if !name.is_empty() {
                    gifts.push((name, num));
                }
            }
            _ => {
                if r.skip(wt).is_none() {
                    break;
                }
            }
        }
    }

    if !switch {
        return Vec::new();
    }

    gifts
        .into_iter()
        .map(|(gift_name, count)| Event::Gift {
            uname: uname.clone(),
            uid,
            gift_name,
            count,
        })
        .collect()
}

/// 按 `cmd` 分发。认不出来的返回 None（B 站消息类型几十种，绝大部分不需要落盘）。
/// 注意：`SEND_GIFT_V2` 一条消息可能有多件礼物，这个函数返回不了多条，
/// 写盘那条路请用 [`parse_events`]。
pub fn parse_event(json: &str) -> Option<Event> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let cmd_raw = v.get("cmd").and_then(|x| x.as_str())?;
    let cmd = cmd_raw.split(':').next().unwrap_or(cmd_raw);

    match cmd {
        "DANMU_MSG" => {
            let info = v.get("info")?.as_array()?;
            let text = info.get(1).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let user = info.get(2).and_then(|x| x.as_array());
            let uid = user
                .and_then(|u| u.first())
                .and_then(|x| x.as_i64())
                .unwrap_or(0);
            let uname = user
                .and_then(|u| u.get(1))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let head = info.first().and_then(|x| x.as_array());
            let mode = head.and_then(|h| h.get(1)).and_then(|x| x.as_i64()).unwrap_or(1);
            let size = head.and_then(|h| h.get(2)).and_then(|x| x.as_i64()).unwrap_or(25);
            let color = head
                .and_then(|h| h.get(3))
                .and_then(|x| x.as_i64())
                .unwrap_or(0xFF_FFFF);
            let st = head.and_then(|h| h.get(4)).and_then(|x| x.as_i64()).unwrap_or(0);
            let guard = info.get(7).and_then(|x| x.as_i64()).unwrap_or(0);
            Some(Event::Dm {
                text,
                uname,
                uid,
                mode,
                size,
                color,
                st,
                guard,
            })
        }
        "SEND_GIFT" => {
            let d = v.get("data")?;
            Some(Event::Gift {
                uname: d.get("uname").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                uid: d.get("uid").and_then(|x| x.as_i64()).unwrap_or(0),
                gift_name: d
                    .get("giftName")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                count: d.get("num").and_then(|x| x.as_i64()).unwrap_or(0),
            })
        }
        "SUPER_CHAT_MESSAGE" => {
            let d = v.get("data")?;
            Some(Event::Sc {
                text: d
                    .get("message")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                uname: d
                    .get("user_info")
                    .and_then(|u| u.get("uname"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                uid: d.get("uid").and_then(|x| x.as_i64()).unwrap_or(0),
                price: d.get("price").and_then(|x| x.as_f64()).unwrap_or(0.0),
                keep: d.get("time").and_then(|x| x.as_i64()).unwrap_or(0),
            })
        }
        "GUARD_BUY" => {
            let d = v.get("data")?;
            Some(Event::Guard {
                uname: d
                    .get("username")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                uid: d.get("uid").and_then(|x| x.as_i64()).unwrap_or(0),
                level: d.get("guard_level").and_then(|x| x.as_i64()).unwrap_or(0),
                count: d.get("num").and_then(|x| x.as_i64()).unwrap_or(0),
            })
        }
        _ => None,
    }
}

/// 一个弹幕文件对应一次录制分段。
pub struct DmWriter {
    w: BufWriter<File>,
    t0: Instant,
    pending: u32,
    flush_every: u32,
    pub count_dm: u64,
    pub count_sc: u64,
    pub count_gift: u64,
    pub count_guard: u64,
    opts: WriteOpts,
}

#[derive(Debug, Clone)]
pub struct WriteOpts {
    pub super_chat: bool,
    pub gift: bool,
    pub guard: bool,
    pub flush_interval: u32,
    /// 给每个元素加 `raw` 属性，塞进原始 JSON（对应官方 recordDanmakuRaw）
    pub raw: bool,
}

impl Default for WriteOpts {
    fn default() -> Self {
        WriteOpts {
            super_chat: true,
            gift: true,
            guard: true,
            flush_interval: 20,
            raw: false,
        }
    }
}

impl DmWriter {
    pub fn create(path: &Path, meta: &RoomMeta, opts: WriteOpts) -> Result<DmWriter, String> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let f = File::create(path).map_err(|e| format!("创建弹幕文件 {} 失败: {e}", path.display()))?;
        let flush_every = opts.flush_interval.max(1);
        let mut w = DmWriter {
            w: BufWriter::with_capacity(64 * 1024, f),
            t0: Instant::now(),
            pending: 0,
            flush_every,
            count_dm: 0,
            count_sc: 0,
            count_gift: 0,
            count_guard: 0,
            opts,
        };
        w.write_head(meta)?;
        Ok(w)
    }

    fn write_head(&mut self, meta: &RoomMeta) -> Result<(), String> {
        let head = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
             <?xml-stylesheet type=\"text/xsl\" href=\"#s\"?>\r\n\
             <i>\r\n  \
             <!--\nmikufans录播姬 {ver}\nhttps://rec.danmuji.org/user/danmaku/\n\
             本文件的弹幕信息兼容mikufans主站视频弹幕XML格式\n\
             本XML自带样式可以在浏览器里打开（推荐使用Chrome）\n\n\
             sc 为SuperChat\ngift为礼物\nguard为上船\n\n\
             attribute \"raw\" 为原始数据\n-->\r\n  \
             <chatserver>chat.bilibili.com</chatserver>\r\n  \
             <chatid>0</chatid>\r\n  \
             <mission>0</mission>\r\n  \
             <maxlimit>1000</maxlimit>\r\n  \
             <state>0</state>\r\n  \
             <real_name>0</real_name>\r\n  \
             <source>0</source>\r\n  \
             <BililiveRecorder version=\"{ver2}\" />\r\n  \
             <BililiveRecorderRecordInfo roomid=\"{roomid}\" shortid=\"{shortid}\" name=\"{name}\" title=\"{title}\" areanameparent=\"{ap}\" areanamechild=\"{ac}\" start_time=\"{st}\" />\r\n  \
             <BililiveRecorderXmlStyle>{style}</BililiveRecorderXmlStyle>\r\n",
            ver = esc(&meta.version),
            ver2 = attr(&meta.version),
            roomid = meta.room_id,
            shortid = meta.short_id,
            name = attr(&meta.name),
            title = attr(&meta.title),
            ap = attr(&meta.area_parent),
            ac = attr(&meta.area_child),
            st = iso_now(),
            style = STYLE,
        );
        self.w
            .write_all(head.as_bytes())
            .map_err(|e| format!("写弹幕文件头失败: {e}"))
    }

    fn ts(&self) -> f64 {
        self.t0.elapsed().as_secs_f64().max(0.0)
    }

    /// 处理一条原始 JSON；返回是否写入了内容。
    pub fn on_json(&mut self, json: &str) -> bool {
        let evs = parse_events(json);
        if evs.is_empty() {
            return false;
        }
        let ts = self.ts();
        // 原始数据：官方把「弹幕的 info 数组 / 其他事件的 data 对象」塞进 raw 属性。
        // 只在开关打开时多解析一次，平时不付这个成本。
        let raw_attr = if self.opts.raw {
            raw_payload(json)
                .map(|s| format!(" raw=\"{}\"", attr(&s)))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let mut wrote = false;
        let mut line = String::with_capacity(256);
        for ev in evs {
            wrote |= self.push_event(&mut line, ev, ts, &raw_attr);
        }

        if wrote {
            if self.w.write_all(line.as_bytes()).is_err() {
                return false;
            }
            self.pending += 1;
            if self.pending >= self.flush_every {
                let _ = self.w.flush();
                self.pending = 0;
            }
        }
        wrote
    }

    /// 把一条事件追加成一行 XML；开关关掉的不写，返回是否写了。
    fn push_event(&mut self, line: &mut String, ev: Event, ts: f64, raw_attr: &str) -> bool {
        let mut wrote = false;
        match ev {
            Event::Dm {
                text,
                uname,
                uid,
                mode,
                size,
                color,
                st,
                guard,
            } => {
                let _ = guard; // C# 版把它写进 p 的第 8 位，这里保持 0，与旧文件兼容
                line.push_str(&format!(
                    "  <d p=\"{ts:.3},{mode},{size},{color},{st},0,{uid},0\" user=\"{}\"{raw_attr}>{}</d>\r\n",
                    attr(&uname),
                    esc(&text)
                ));
                self.count_dm += 1;
                wrote = true;
            }
            Event::Sc {
                text,
                uname,
                uid,
                price,
                keep,
            } => {
                if self.opts.super_chat {
                    line.push_str(&format!(
                        "  <sc ts=\"{ts:.3}\" user=\"{}\" uid=\"{uid}\" price=\"{price}\" time=\"{keep}\"{raw_attr}>{}</sc>\r\n",
                        attr(&uname),
                        esc(&text)
                    ));
                    self.count_sc += 1;
                    wrote = true;
                }
            }
            Event::Gift {
                uname,
                uid,
                gift_name,
                count,
            } => {
                if self.opts.gift {
                    line.push_str(&format!(
                        "  <gift ts=\"{ts:.3}\" user=\"{}\" uid=\"{uid}\" giftname=\"{}\" giftcount=\"{count}\"{raw_attr} />\r\n",
                        attr(&uname),
                        attr(&gift_name)
                    ));
                    self.count_gift += 1;
                    wrote = true;
                }
            }
            Event::Guard {
                uname,
                uid,
                level,
                count,
            } => {
                if self.opts.guard {
                    line.push_str(&format!(
                        "  <guard ts=\"{ts:.3}\" user=\"{}\" uid=\"{uid}\" level=\"{level}\" count=\"{count}\"{raw_attr} />\r\n",
                        attr(&uname)
                    ));
                    self.count_guard += 1;
                    wrote = true;
                }
            }
        }
        wrote
    }

    /// 收尾：补上根元素结束标签并落盘。
    pub fn finish(&mut self) {
        let _ = self.w.write_all(b"</i>\r\n");
        let _ = self.w.flush();
    }
}

/// 弹幕录制配置，来源是 `/api/config/global` 的那几个 recordDanmaku* 键。
#[derive(Debug, Clone)]
pub struct DmCfg {
    pub enabled: bool,
    pub super_chat: bool,
    pub gift: bool,
    pub guard: bool,
    pub flush: u32,
    /// 在 XML 里附带原始 JSON
    pub raw: bool,
    pub cookie: String,
}

impl Default for DmCfg {
    fn default() -> Self {
        // 与 /api/config/default 一致：默认不录，SC 与上舰开、礼物关
        DmCfg {
            enabled: false,
            super_chat: true,
            gift: false,
            guard: true,
            flush: 20,
            raw: false,
            cookie: String::new(),
        }
    }
}

impl DmCfg {
    fn write_opts(&self) -> WriteOpts {
        WriteOpts {
            super_chat: self.super_chat,
            gift: self.gift,
            guard: self.guard,
            flush_interval: self.flush.max(1),
            raw: self.raw,
        }
    }
}

/// 当前时间的 Unix 毫秒，用来判断弹幕连接是否还活着。
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 一次录制会话里所有共享状态。用 Arc 包起来，录制线程和弹幕线程各持一份。
struct DmInner {
    writer: Mutex<Option<DmWriter>>,
    /// 已经收尾的历史文件累计 (弹幕, SC, 礼物, 上舰)
    totals: Mutex<(u64, u64, u64, u64)>,
    stop: AtomicBool,
    msgs: AtomicU64,
    connects: AtomicU64,
    errors: AtomicU64,
    last_error: Mutex<String>,
    opts: WriteOpts,
    /// 当前 WebSocket 是否连着
    conn_up: AtomicBool,
    /// 最近一次收到任何包的时间（Unix 毫秒），用来识别“连上但一个字节都不推”的死连接
    last_activity_ms: AtomicU64,
}

/// 轻量句柄：能 clone，给录制侧换段用，不持有线程。
#[derive(Clone)]
pub struct DmSink(Arc<DmInner>);

impl DmSink {
    /// 换段：旧文件收尾，新文件开张。
    pub fn switch_to(&self, path: &Path, meta: &RoomMeta) -> Result<(), String> {
        let mut g = self.0.writer.lock().map_err(|_| "弹幕写入锁坏了".to_string())?;
        if let Some(mut old) = g.take() {
            old.finish();
            if let Ok(mut t) = self.0.totals.lock() {
                t.0 += old.count_dm;
                t.1 += old.count_sc;
                t.2 += old.count_gift;
                t.3 += old.count_guard;
            }
        }
        match DmWriter::create(path, meta, self.0.opts.clone()) {
            Ok(w) => {
                *g = Some(w);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// 全部已收尾文件 + 当前文件的累计 (弹幕, SC, 礼物, 上舰)
    pub fn totals(&self) -> (u64, u64, u64, u64) {
        let mut t = self.0.totals.lock().map(|g| *g).unwrap_or((0, 0, 0, 0));
        if let Ok(g) = self.0.writer.lock() {
            if let Some(w) = g.as_ref() {
                t.0 += w.count_dm;
                t.1 += w.count_sc;
                t.2 += w.count_gift;
                t.3 += w.count_guard;
            }
        }
        t
    }

    /// (消息数, 建连次数, 错误次数, 最后一次错误)
    pub fn stats(&self) -> (u64, u64, u64, String) {
        (
            self.0.msgs.load(Ordering::Relaxed),
            self.0.connects.load(Ordering::Relaxed),
            self.0.errors.load(Ordering::Relaxed),
            self.0.last_error.lock().map(|s| s.clone()).unwrap_or_default(),
        )
    }

    /// 当前文件已写入的条数 (弹幕, SC, 礼物, 上舰)
    pub fn current_counts(&self) -> (u64, u64, u64, u64) {
        match self.0.writer.lock() {
            Ok(g) => match g.as_ref() {
                Some(w) => (w.count_dm, w.count_sc, w.count_gift, w.count_guard),
                None => (0, 0, 0, 0),
            },
            Err(_) => (0, 0, 0, 0),
        }
    }
}

/// 弹幕会话本体：持有后台线程，负责停线程与收尾最后一份文件。
pub struct DmSession {
    sink: DmSink,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DmSession {
    pub fn start(room_id: i64, cfg: DmCfg) -> DmSession {
        let inner = Arc::new(DmInner {
            writer: Mutex::new(None),
            totals: Mutex::new((0, 0, 0, 0)),
            stop: AtomicBool::new(false),
            msgs: AtomicU64::new(0),
            connects: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            last_error: Mutex::new(String::new()),
            opts: cfg.write_opts(),
            conn_up: AtomicBool::new(false),
            last_activity_ms: AtomicU64::new(0),
        });

        let shared = inner.clone();
        let cookie = cfg.cookie.clone();

        let handle = std::thread::spawn(move || {
            let client = crate::bili::client();
            while !shared.stop.load(Ordering::Relaxed) {
                let mut conn = match crate::danmaku::DanmakuConn::connect_with_cookie(
                    &client,
                    crate::danmaku::DEFAULT_API_HOST,
                    room_id,
                    "",
                    crate::bili::UA,
                    &cookie,
                ) {
                    Ok(c) => {
                        shared.connects.fetch_add(1, Ordering::Relaxed);
                        shared.conn_up.store(true, Ordering::Relaxed);
                        shared.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                        c
                    }
                    Err(e) => {
                        shared.errors.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut s) = shared.last_error.lock() {
                            *s = e;
                        }
                        // 退避 3 秒，期间随时可以被叫停
                        for _ in 0..30 {
                            if shared.stop.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        continue;
                    }
                };

                while !shared.stop.load(Ordering::Relaxed) {
                    let mut batch: Vec<String> = Vec::new();
                    match conn.pump(Duration::from_millis(500), &mut |j| batch.push(j.to_string())) {
                        Ok(_) => {}
                        Err(e) => {
                            shared.errors.fetch_add(1, Ordering::Relaxed);
                            shared.conn_up.store(false, Ordering::Relaxed);
                            if let Ok(mut s) = shared.last_error.lock() {
                                *s = e;
                            }
                            break;
                        }
                    }
                    if batch.is_empty() {
                        continue;
                    }
                    shared.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                    shared.msgs.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    // 批量写，减少抢锁次数；文件还没开就先丢掉
                    if let Ok(mut g) = shared.writer.lock() {
                        if let Some(dw) = g.as_mut() {
                            for j in &batch {
                                dw.on_json(j);
                            }
                        }
                    }
                }
                conn.close();
                shared.conn_up.store(false, Ordering::Relaxed);
                if !shared.stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
        });

        DmSession {
            sink: DmSink(inner),
            handle: Some(handle),
        }
    }

    pub fn sink(&self) -> DmSink {
        self.sink.clone()
    }

    /// 弹幕此刻算不算“在正常工作”：
    /// 连接还在，并且 120 秒内收到过东西。光连上不算——新 comet 节点
    /// 会握手成功但一个字节都不推，只看连接状态会一直显示正常。
    pub fn is_connected(&self) -> bool {
        if !self.sink.0.conn_up.load(Ordering::Relaxed) {
            return false;
        }
        let last = self.sink.0.last_activity_ms.load(Ordering::Relaxed);
        last > 0 && now_ms().saturating_sub(last) < 120_000
    }

    /// 会话结束：停线程、结束当前文件。
    pub fn finish(&mut self) {
        self.sink.0.stop.store(true, Ordering::Relaxed);
        if let Ok(mut g) = self.sink.0.writer.lock() {
            if let Some(mut w) = g.take() {
                w.finish();
                if let Ok(mut t) = self.sink.0.totals.lock() {
                    t.0 += w.count_dm;
                    t.1 += w.count_sc;
                    t.2 += w.count_gift;
                    t.3 += w.count_guard;
                }
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml_specials() {
        assert_eq!(esc("a<b>c&d\"e'f"), "a&lt;b&gt;c&amp;d&quot;e&apos;f");
        assert_eq!(esc("正常弹幕"), "正常弹幕");
        assert_eq!(esc("含\u{0}控制\u{7}符"), "含控制符");
    }

    #[test]
    fn parses_danmu_msg() {
        let json = r#"{"cmd":"DANMU_MSG:4:0:2:2:2:0","info":[[1,1,25,16777215,1796582928947,0,0,"",0],"\u5f39\u5e55\u5185\u5bb9",[123456,"\u7528\u6237"],0,0,null,0,3]}"#;
        match parse_event(json).unwrap() {
            Event::Dm { text, uname, uid, mode, size, color, st, guard } => {
                assert_eq!(text, "弹幕内容");
                assert_eq!(uname, "用户");
                assert_eq!(uid, 123456);
                assert_eq!(mode, 1);
                assert_eq!(size, 25);
                assert_eq!(color, 16777215);
                assert_eq!(st, 1796582928947);
                assert_eq!(guard, 3);
            }
            other => panic!("解析成了 {other:?}"),
        }
    }

    #[test]
    fn parses_gift_and_sc() {
        let gift = r#"{"cmd":"SEND_GIFT","data":{"giftName":"辣条","uname":"A","uid":7,"num":3}}"#;
        match parse_event(gift).unwrap() {
            Event::Gift { gift_name, count, uid, .. } => {
                assert_eq!(gift_name, "辣条");
                assert_eq!(count, 3);
                assert_eq!(uid, 7);
            }
            o => panic!("{o:?}"),
        }
        let sc = r#"{"cmd":"SUPER_CHAT_MESSAGE","data":{"message":"加油","uid":9,"price":30,"time":60,"user_info":{"uname":"B"}}}"#;
        match parse_event(sc).unwrap() {
            Event::Sc { text, uname, price, keep, .. } => {
                assert_eq!(text, "加油");
                assert_eq!(uname, "B");
                assert_eq!(price, 30.0);
                assert_eq!(keep, 60);
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn ignores_unknown_cmd() {
        assert!(parse_event(r#"{"cmd":"ONLINE_RANK_COUNT","data":{}}"#).is_none());
        assert!(parse_event("not json").is_none());
    }

    #[test]
    fn writes_valid_xml_file() {
        let dir = std::env::temp_dir().join("rs_dm_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("t.xml");
        let meta = RoomMeta {
            room_id: 1743783069,
            short_id: 0,
            name: "鱼吃鲨鲨".into(),
            title: "标题&测试".into(),
            area_parent: "娱乐".into(),
            area_child: "聊天".into(),
            version: "1.0.0".into(),
        };
        let mut w = DmWriter::create(&path, &meta, WriteOpts::default()).unwrap();
        assert!(w.on_json(r#"{"cmd":"DANMU_MSG","info":[[1,1,25,16777215,1796582928947,0,0,"",0],"hi",[1,"u"],0,0,null,0,0]}"#));
        assert!(!w.on_json(r#"{"cmd":"ONLINE_RANK_COUNT","data":{}}"#));
        w.finish();
        let s = std::fs::read_to_string(&path).unwrap();
        assert!(s.starts_with("<?xml version=\"1.0\""));
        assert!(s.contains("<i>"));
        assert!(s.contains("</i>"));
        assert!(s.contains("title=\"标题&amp;测试\""));
        assert!(s.contains("<d p=\"0.0"), "时间戳应从小数开始");
        assert_eq!(w.count_dm, 1);
    }

    #[test]
    fn civil_from_days_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2026-12-07 = 1970 起第 20794 天
        assert_eq!(civil_from_days(20794), (2026, 12, 7));
    }

    #[test]
    fn parses_send_gift_v2_protobuf() {
        // 真实样本（德云色 545068，2026-12-07）：一条「粉丝团灯牌」
        let pb = "CIGR5hQSEOaxn+WMly3oirHlt7LlvIAaSmh0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9mYWNlL2ExMTBkNDY3YjdhMjE3MjE3NzgxMjNlMWY0NDFhMDc0ZTAzZGJjOWEuanBnQiUIlbWVBCgaMgnlvrfkupHoibI4zKoYQMyqGEjxkaIDUMyqGFgBUv0FCLzzARIP57KJ5Lid5Zui54Gv54mMGAEgAShkMGQ4ZEIEZ29sZEoTNDg0NzIzNjI2NjUxMDcyOTcyOFC+29jYBlgBYjpiYXRjaDpnaWZ0OmNvbWJvX2lkOjQzNjE2Mzg1Ojg3Mzk0Nzc6MzExNjQ6MTc5NjYxNTYxNC4yODEzaApwZHgFhQEAAIA/iAEBkgEG5oqV5ZaCwAHL0buwAeoBHAoV6ICB5a6e5oao5Y6a55qE56yR56yREJW1lQSKArMCCJW1lQQSqwIKFeiAgeWunuaGqOWOmueahOeskeeskRJKaHR0cHM6Ly9pMC5oZHNsYi5jb20vYmZzL2ZhY2UvNTlkYTMyOWE1MzZiMTQ4YjBlOGQxOTE0M2I2ODZkMmRhMDZkYWQ5My5qcGcyYwoV6ICB5a6e5oao5Y6a55qE56yR56yREkpodHRwczovL2kwLmhkc2xiLmNvbS9iZnMvZmFjZS81OWRhMzI5YTUzNmIxNDhiMGU4ZDE5MTQzYjY4NmQyZGEwNmRhZDkzLmpwZzphCAISXWJpbGliaWxpIDIwMjLnmb7lpKdVUOS4u+OAgTIwMjLnm7Tmkq3lubTluqblvLnluZXkurrmsJTlpZZVUOS4u+OAgeiBjOS4mua4uOaIj+ino+ivtOWtmeS6mum+mZICBwiM4NcCEAGaAuUBCkpodHRwczovL3MxLmhkc2xiLmNvbS9iZnMvbGl2ZS9lMDUxZGZkNDU1NzY3OGY4ZWRjYWM0OTkzZWQwMGEwOTM1Y2JkOWNjLnBuZxJLaHR0cHM6Ly9pMC5oZHNsYi5jb20vYmZzL2xpdmUvMzJiNzk5MTIwZTE2MTRmYTYyNzViNmQxNWRhN2E1MmIyMWRkMDE5ZC53ZWJwKkpodHRwczovL2kwLmhkc2xiLmNvbS9iZnMvbGl2ZS84MTZmOGI3YWEyMTMyODg4ZmNlOTI4Y2RmYjE3YjljZjIxY2MwODIzLmdpZqoCFAgBEgcI9bfwAhACEgcIjODXAhABWAFqAggGerYCCIGR5hQSywEKEOaxn+WMly3oirHlt7LlvIASSmh0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9mYWNlL2ExMTBkNDY3YjdhMjE3MjE3NzgxMjNlMWY0NDFhMDc0ZTAzZGJjOWEuanBnMl4KEOaxn+WMly3oirHlt7LlvIASSmh0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9mYWNlL2ExMTBkNDY3YjdhMjE3MjE3NzgxMjNlMWY0NDFhMDc0ZTAzZGJjOWEuanBnOgsg////////////ARphCgnlvrfkupHoibIQGhjMqhgg8ZGiAyjMqhgwzKoYSAFQlbWVBGCuSXoJIzNGQjRGNjk5ggEJIzNGQjRGNjk5igEJIzNGQjRGNjk5kgEHI0ZGRkZGRpoBCSMzRkI0RjZFNg==";
        let json = format!(
            r#"{{"cmd":"SEND_GIFT_V2","danmu":{{"area":1}},"data":{{"dmscore":140,"pb":"{pb}"}}}}"#
        );
        let evs = parse_events(&json);
        assert_eq!(evs.len(), 1, "应拆出一条礼物");
        match &evs[0] {
            Event::Gift { uname, uid, gift_name, count } => {
                assert_eq!(uname, "江北-花已开");
                assert_eq!(*uid, 43_616_385);
                assert_eq!(gift_name, "粉丝团灯牌");
                assert_eq!(*count, 1);
            }
            _ => panic!("应为礼物事件"),
        }

        // 没有 pb 的 V2、坏 base64 都不能炸
        assert!(parse_events(r#"{"cmd":"SEND_GIFT_V2","data":{"dmscore":476}}"#).is_empty());
        assert!(parse_events(r#"{"cmd":"SEND_GIFT_V2","data":{"pb":"not base64!"}}"#).is_empty());
    }

    /// 用最小 protobuf 拼一条 SEND_GIFT_V2。真实样本只覆盖得到「单礼物 + switch=1」，
    /// 「一条多礼物」和「switch=0」这两种只能自己拼。
    fn synth_gift_v2(switch: u64, gifts: &[(&str, u64)]) -> String {
        fn varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let b = (v & 0x7f) as u8;
                v >>= 7;
                if v == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn field_bytes(f: u64, body: &[u8], out: &mut Vec<u8>) {
            varint(f << 3 | 2, out);
            varint(body.len() as u64, out);
            out.extend_from_slice(body);
        }

        let mut b = Vec::new();
        varint(1 << 3, &mut b); // #1 uid
        varint(42, &mut b);
        field_bytes(2, "甲".as_bytes(), &mut b); // #2 uname
        for (name, count) in gifts {
            let mut g = Vec::new();
            field_bytes(2, name.as_bytes(), &mut g); // #2 礼物名
            varint(3 << 3, &mut g); // #3 数量
            varint(*count, &mut g);
            field_bytes(10, &g, &mut b); // #10 礼物项
        }
        varint(11 << 3, &mut b); // #11 switch
        varint(switch, &mut b);

        use base64::Engine as _;
        let pb = base64::engine::general_purpose::STANDARD.encode(&b);
        format!(r#"{{"cmd":"SEND_GIFT_V2","data":{{"pb":"{pb}"}}}}"#)
    }

    #[test]
    fn gift_v2_splits_multiple_gifts_and_respects_switch() {
        let evs = parse_events(&synth_gift_v2(1, &[("辣条", 2), ("小花花", 5)]));
        assert_eq!(evs.len(), 2, "一条消息两件礼物应拆成两条");
        let names: Vec<&str> = evs
            .iter()
            .map(|e| match e {
                Event::Gift { gift_name, .. } => gift_name.as_str(),
                _ => panic!("应全是礼物事件"),
            })
            .collect();
        assert_eq!(names, vec!["辣条", "小花花"]);
        match &evs[1] {
            Event::Gift { uname, uid, count, .. } => {
                assert_eq!(uname, "甲");
                assert_eq!(*uid, 42);
                assert_eq!(*count, 5);
            }
            _ => unreachable!(),
        }

        // switch=false：官方 C# 与网页端都按普通消息丢弃，不写礼物
        assert!(parse_events(&synth_gift_v2(0, &[("辣条", 1)])).is_empty());
    }

    #[test]
    fn one_v2_message_writes_two_gift_lines() {
        let dir = std::env::temp_dir().join(format!("rsdm_v2_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("g.xml");
        let mut o = WriteOpts::default();
        o.gift = true;
        let mut w = DmWriter::create(&p, &RoomMeta::default(), o).unwrap();
        assert!(w.on_json(&synth_gift_v2(1, &[("辣条", 2), ("小花花", 5)])));
        w.finish();
        let s = std::fs::read_to_string(&p).unwrap();
        assert_eq!(s.matches("<gift").count(), 2, "两件礼物要写两行: {s}");
        assert_eq!(w.count_gift, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod raw_attr_tests {
    use super::*;

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rsdm_{}_{}", tag, std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("t.xml")
    }

    #[test]
    fn raw_payload_takes_info_for_danmaku_and_data_for_gift() {
        let dm = r#"{"cmd":"DANMU_MSG","info":[[0,1],"hi",[123,"A"]],"other":1}"#;
        let got = raw_payload(dm).unwrap();
        assert!(got.starts_with('['), "弹幕应取 info 数组: {got}");
        assert!(got.contains("123"));

        let gift = r#"{"cmd":"SEND_GIFT","data":{"uid":7,"giftName":"辣条"}}"#;
        let got = raw_payload(gift).unwrap();
        assert!(got.starts_with('{'), "礼物应取 data 对象: {got}");
        assert!(got.contains("辣条"));
    }

    #[test]
    fn raw_off_produces_no_attribute() {
        let p = tmp_path("off");
        let mut o = WriteOpts::default();
        o.raw = false;
        let mut w = DmWriter::create(&p, &RoomMeta::default(), o).unwrap();
        w.on_json(r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1,0,0,"x",0,0],"?",[9,"甲"]]}"#);
        w.finish();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("raw="), "开关关着不该出现 raw 属性");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn raw_on_embeds_original_json_escaped() {
        let p = tmp_path("on");
        let mut o = WriteOpts::default();
        o.raw = true;
        let mut w = DmWriter::create(&p, &RoomMeta::default(), o).unwrap();
        // 带双引号的内容，验证属性内的引号被转义
        w.on_json(r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1,0,0,"x",0,0],"说\"你好\"",[9,"甲"]]}"#);
        w.finish();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains(" raw=\""), "应有 raw 属性: {text}");
        assert!(!text.contains(r#"raw="{"#), "属性里的引号必须转义，否则 XML 断掉");
        assert!(text.contains("&quot;"), "引号应转成 &quot;");
        let _ = std::fs::remove_file(&p);
    }
}
