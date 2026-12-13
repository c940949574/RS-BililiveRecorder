//! 弹幕 XML 写出与会话：`DmWriter` 负责落盘，`DmSession` 负责连接/重连/统计。

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use regex::Regex;

use super::*;
/// 一个弹幕文件对应一次录制分段。
pub struct DmWriter {
    w: BufWriter<File>,
    /// 被过滤掉的弹幕原样落到 `<主文件>.dropped.jsonl`；没配规则时为 None，不建文件
    dropped: Option<BufWriter<File>>,
    t0: Instant,
    pending: u32,
    /// dropped 文件自己的攒批计数，跟主文件的 pending 分开
    pending_dropped: u32,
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
    /// 弹幕过滤规则（已编译）。命中任一规则的消息不写 XML，改落到 dropped.jsonl
    pub filter: Vec<Regex>,
}

impl Default for WriteOpts {
    fn default() -> Self {
        WriteOpts {
            super_chat: true,
            gift: true,
            guard: true,
            flush_interval: 20,
            raw: false,
            filter: Vec::new(),
        }
    }
}

/// 被过滤弹幕的落盘路径：把主文件的扩展名换成 `.dropped.jsonl`，
/// 和主文件同目录、同前缀，切片时天然跟着换。
fn dropped_path(path: &Path) -> std::path::PathBuf {
    path.with_extension("dropped.jsonl")
}

/// 每行一个正则；空行和 `#` 开头的注释行跳过，编译失败的行静默丢弃
/// （和 `titleFilterPatterns` 一个口径：别让一条写错的正则把整场弹幕录死）。
fn compile_filters(src: &str) -> Vec<Regex> {
    src.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| Regex::new(l).ok())
        .collect()
}

impl DmWriter {
    pub fn create(path: &Path, meta: &RoomMeta, opts: WriteOpts) -> Result<DmWriter, String> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let f =
            File::create(path).map_err(|e| format!("创建弹幕文件 {} 失败: {e}", path.display()))?;
        let flush_every = opts.flush_interval.max(1);
        // 只有配了过滤规则才建 dropped 文件：没规则就没有“被丢掉的东西”，
        // 免得每个弹幕文件旁边白多一个空文件
        let dropped = if opts.filter.is_empty() {
            None
        } else {
            let p = dropped_path(path);
            match File::create(&p) {
                Ok(f) => Some(BufWriter::with_capacity(64 * 1024, f)),
                Err(e) => {
                    // 建不出来不影响正常录制，丢掉过滤反而会把该丢的弹幕留在主文件里
                    // ——这里宁可让主文件也不写（filter 已生效），所以只记一笔，不报错
                    eprintln!("创建过滤弹幕文件 {} 失败: {e}", p.display());
                    None
                }
            }
        };
        let mut w = DmWriter {
            w: BufWriter::with_capacity(64 * 1024, f),
            dropped,
            t0: Instant::now(),
            pending: 0,
            pending_dropped: 0,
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
        if std::env::var("RS_WS_DEBUG").is_ok() {
            let cmd = json
                .split("\"cmd\":\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .unwrap_or("?");
            eprintln!("[dm] cmd={cmd}");
        }
        let evs = parse_events(json);
        if evs.is_empty() {
            return false;
        }
        // 过滤只作用在「本来会写进文件」的消息上：进场、点赞这类本来就不写的事件
        // 不算被过滤，否则 dropped 里全是噪声，看不出规则到底丢了什么。
        if !self.opts.filter.is_empty() && evs.iter().any(|ev| self.filter_hits(ev)) {
            self.push_dropped(json);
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

    /// 把被过滤掉的消息原样写进 dropped.jsonl（一行一条原始 JSON）。
    /// 主文件那边不写，这里也不能因为写失败就去写主文件——过滤的语义是「这条不要」。
    fn push_dropped(&mut self, json: &str) {
        let Some(d) = self.dropped.as_mut() else {
            return;
        };
        let _ = d.write_all(json.as_bytes());
        let _ = d.write_all(b"\n");
        self.pending_dropped += 1;
        if self.pending_dropped >= self.flush_every {
            if let Some(d) = self.dropped.as_mut() {
                let _ = d.flush();
            }
            self.pending_dropped = 0;
        }
    }

    /// 一条事件要不要被过滤。匹配对象是「昵称 + 空格 + 文本」，不是原始 JSON：
    /// JSON 里文本字段排在昵称前面，XML 里昵称属性排在文本前面，直接怼原始串
    /// 总有一边写不对（写成 `user="鲨鲨泥".*进来了` 就永远不命中）。按人读的顺序
    /// 拼起来，规则写成「谁 说了什么」就对了。
    fn filter_hits(&self, ev: &Event) -> bool {
        let Event::Dm { text, uname, .. } = ev else {
            return false;
        };
        let mut s = String::with_capacity(uname.len() + text.len() + 1);
        s.push_str(uname);
        s.push(' ');
        s.push_str(text);
        self.opts.filter.iter().any(|r| r.is_match(&s))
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
        if let Some(mut d) = self.dropped.take() {
            let _ = d.flush();
        }
    }
}

/// 把一批 JSON 里的状态机消息派发给回调（普通弹幕不触发）。
fn dispatch_live_events(batch: &[String], hook: &Option<DmLiveHook>) {
    let Some(hk) = hook.as_ref() else { return };
    for j in batch {
        if let Some(ev) = crate::dmlog::parse_live_event(j) {
            (hk.0)(&ev);
        }
    }
}

/// 弹幕线程往主日志打字的通道。
///
/// 弹幕线程和录像循环是分开的：录像一旦开始就长时间不回到外层，
/// 所以「连接成功 / 回落 / 连不上」这些事必须由弹幕线程自己上报，
/// 靠录像侧轮询取只能取到开录那一瞬间的状态。
#[derive(Clone)]
pub struct DmLogger(pub std::sync::Arc<dyn Fn(&str, &str) + Send + Sync>);

impl std::fmt::Debug for DmLogger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<logger>")
    }
}

/// 直播状态变化的回调（LIVE / PREPARING / ROOM_CHANGE / ROOM_LOCK / CUT_OFF）。
///
/// 和 [`DmLogger`] 分开是因为这类事件要驱动状态（房间标题、是否在播），
/// 光打一行日志做不到。
#[derive(Clone)]
pub struct DmLiveHook(pub std::sync::Arc<dyn Fn(&crate::dmlog::LiveEvent) + Send + Sync>);

impl std::fmt::Debug for DmLiveHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<live-hook>")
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
    /// 弹幕过滤规则原文（每行一个正则）。命中即不写 XML，改落 dropped.jsonl
    pub filter_src: String,
    pub cookie: String,
    /// 断线后等多久重连，单位毫秒（`timingDanmakuRetry`，C# 默认 9000 且直接用毫秒）
    pub retry_ms: u64,
    /// `danmakuAuthenticateWithStreamerUid`：用主播 uid 鉴权而不是观众 uid
    pub auth_with_streamer_uid: bool,
    /// `networkTransportAllowedAddressFamily`：Any / Ipv4 / Ipv6
    pub family: String,
    /// `danmakuTransport`：0=Random 1=Tcp 2=Ws 3=Wss（C# 枚举原值，默认 3）
    pub transport: i64,
    /// 上报日志用（录像循环长跑，弹幕状态不能指望它来取）
    pub logger: Option<DmLogger>,
    /// 直播状态变化（LIVE / PREPARING / ROOM_CHANGE / ROOM_LOCK / CUT_OFF）
    pub on_live: Option<DmLiveHook>,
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
            filter_src: String::new(),
            cookie: String::new(),
            retry_ms: 9_000,
            auth_with_streamer_uid: false,
            family: "Any".into(),
            transport: 3,
            logger: None,
            on_live: None,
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
            // 编译只做一次（会话开始时），之后每条只做匹配
            filter: compile_filters(&self.filter_src),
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
    /// 落盘参数（开关、攒批、过滤正则）。分段时会被重算一次，
    /// 所以这里是 RwLock：写只在换段那次，读（每条弹幕）只拿读锁。
    opts: RwLock<WriteOpts>,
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
        let opts = self
            .0
            .opts
            .read()
            .map(|g| g.clone())
            .map_err(|_| "弹幕配置锁坏了".to_string())?;
        let mut g = self
            .0
            .writer
            .lock()
            .map_err(|_| "弹幕写入锁坏了".to_string())?;
        if let Some(mut old) = g.take() {
            old.finish();
            if let Ok(mut t) = self.0.totals.lock() {
                t.0 += old.count_dm;
                t.1 += old.count_sc;
                t.2 += old.count_gift;
                t.3 += old.count_guard;
            }
        }
        match DmWriter::create(path, meta, opts) {
            Ok(w) => {
                *g = Some(w);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// 换配置：下一次 `switch_to`（也就是下一个录制分段）开始生效。
    /// 只替换落盘参数，连接、统计、已写的内容都不动——所以换段时才调，
    /// 别在两条弹幕之间换，否则同一个文件会前后用两套规则。
    pub fn reload(&self, cfg: &DmCfg) {
        if let Ok(mut g) = self.0.opts.write() {
            *g = cfg.write_opts();
        }
    }

    /// 把一条原始 JSON 直接喂给当前文件（测试与离线回放用）
    pub fn push_json(&self, json: &str) {
        if let Ok(mut g) = self.0.writer.lock() {
            if let Some(w) = g.as_mut() {
                w.on_json(json);
            }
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
            self.0
                .last_error
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default(),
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

/// 造一个不连网的 sink，专门用来测「换段 / 换配置」这条路径
#[cfg(test)]
pub fn test_sink(cfg: &DmCfg) -> DmSink {
    DmSink(Arc::new(DmInner {
        writer: Mutex::new(None),
        totals: Mutex::new((0, 0, 0, 0)),
        stop: AtomicBool::new(false),
        msgs: AtomicU64::new(0),
        connects: AtomicU64::new(0),
        errors: AtomicU64::new(0),
        last_error: Mutex::new(String::new()),
        opts: RwLock::new(cfg.write_opts()),
        conn_up: AtomicBool::new(false),
        last_activity_ms: AtomicU64::new(0),
    }))
}

/// 弹幕会话本体：持有后台线程，负责停线程与收尾最后一份文件。
pub struct DmSession {
    sink: DmSink,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DmSession {
    pub fn start(room_id: i64, cfg: DmCfg, streamer_uid: i64) -> DmSession {
        let inner = Arc::new(DmInner {
            writer: Mutex::new(None),
            totals: Mutex::new((0, 0, 0, 0)),
            stop: AtomicBool::new(false),
            msgs: AtomicU64::new(0),
            connects: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            last_error: Mutex::new(String::new()),
            opts: RwLock::new(cfg.write_opts()),
            conn_up: AtomicBool::new(false),
            last_activity_ms: AtomicU64::new(0),
        });

        let shared = inner.clone();
        let cookie = cfg.cookie.clone();
        let retry = Duration::from_millis(cfg.retry_ms.max(200));
        // 主播 uid 只在开关打开时才用来鉴权，否则维持观众身份
        let auth_uid = if cfg.auth_with_streamer_uid {
            streamer_uid
        } else {
            0
        };
        let family = crate::ws::Family::from_cfg(&cfg.family);
        let family_name = cfg.family.clone();
        // 弹幕线程自己上报，不等录像循环回来取
        let logger = cfg.logger.clone();
        // 直播状态回调：LIVE / PREPARING / ROOM_CHANGE 这些不写 xml，但要驱动房间状态
        let live_hook = cfg.on_live.clone();
        // danmakuTransport：0=Random 1=Tcp 2=Ws 3=Wss
        let mode = crate::danmaku::Mode::from_cfg_num(cfg.transport);

        let handle = std::thread::spawn(move || {
            let client = crate::bili::client();
            while !shared.stop.load(Ordering::Relaxed) {
                let mut conn = match crate::danmaku::DanmakuConn::connect_full(
                    &client,
                    &crate::bili::api_host(),
                    room_id,
                    "",
                    crate::bili::UA,
                    &cookie,
                    auth_uid,
                    family,
                    mode,
                ) {
                    Ok(c) => {
                        shared.connects.fetch_add(1, Ordering::Relaxed);
                        shared.conn_up.store(true, Ordering::Relaxed);
                        shared.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                        // 每个会话只在第一次连上时报一条：既让人看见真实连的是哪台机器，
                        // 也不会在 9 秒一次的重连里刷屏。
                        if let Some(lg) = logger.as_ref() {
                            let lg = lg.0.as_ref();
                            if shared.connects.load(Ordering::Relaxed) == 1 {
                                if c.fell_back {
                                    lg(
                                        "Warn",
                                        &format!(
                                            "地址族配置 {} 在 {}:{} 没有可用地址，已回落系统默认（B 站弹幕集群只有 IPv4）",
                                            family_name, c.host, c.port
                                        ),
                                    );
                                } else {
                                    lg(
                                        "Info",
                                        &format!(
                                            "已连上 {}:{}（地址族 {}）",
                                            c.host, c.port, family_name
                                        ),
                                    );
                                }
                            }
                        }
                        c
                    }
                    Err(e) => {
                        shared.errors.fetch_add(1, Ordering::Relaxed);
                        // 一直连不上时别静默重试：把首次失败原因带出去，
                        // 否则界面上只看到“未连接”，完全不知道卡在哪一步
                        if let Some(lg) = logger.as_ref() {
                            let lg = lg.0.as_ref();
                            if shared.errors.load(Ordering::Relaxed) == 1 {
                                lg("Warn", &format!("连接失败：{e}"));
                            }
                        }
                        if let Ok(mut s) = shared.last_error.lock() {
                            *s = e;
                        }
                        // 退避 `timingDanmakuRetry`，期间随时可以被叫停
                        let deadline = std::time::Instant::now() + retry;
                        while std::time::Instant::now() < deadline {
                            if shared.stop.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        continue;
                    }
                };

                let mut last_report = std::time::Instant::now();
                if let Some(lg) = logger.as_ref() {
                    let lg = lg.0.as_ref();
                    lg("Info", "弹幕收包循环开始");
                }
                while !shared.stop.load(Ordering::Relaxed) {
                    let mut batch: Vec<String> = Vec::new();
                    match conn.pump(Duration::from_millis(500), &mut |j| {
                        batch.push(j.to_string())
                    }) {
                        Ok(_) => {}
                        Err(e) => {
                            let n = shared.errors.fetch_add(1, Ordering::Relaxed) + 1;
                            shared.conn_up.store(false, Ordering::Relaxed);
                            if n <= 3 {
                                if let Some(lg) = logger.as_ref() {
                                    lg.0.as_ref()("Warn", &format!("弹幕收包中断：{e}"));
                                }
                            }
                            if let Ok(mut s) = shared.last_error.lock() {
                                *s = e;
                            }
                            break;
                        }
                    }
                    // 每 30 秒报一次底层收包情况：分清“房间没人说话”和“一个包都没收到”
                    if last_report.elapsed() >= Duration::from_secs(30) {
                        last_report = std::time::Instant::now();
                        if let Some(lg) = logger.as_ref() {
                            let lg = lg.0.as_ref();
                            let dm_written = shared
                                .writer
                                .lock()
                                .ok()
                                .and_then(|g| g.as_ref().map(|dw| dw.count_dm))
                                .unwrap_or(0);
                            lg(
                                "Info",
                                &format!(
                                    "弹幕收包统计：字节 {}、业务包 {}、认证回执 {}、心跳 {}、拆包异常 {}、已写弹幕 {}、空闲 {:.0}s",
                                    conn.stats.bytes,
                                    conn.stats.msgs,
                                    conn.stats.auth,
                                    conn.stats.pings,
                                    conn.stats.broken,
                                    dm_written,
                                    conn.idle_for().as_secs_f64()
                                ),
                            );
                        }
                    }
                    if batch.is_empty() {
                        continue;
                    }
                    shared.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                    shared.msgs.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    // 状态机消息先处理：弹幕文件还没开（或没开录弹幕）也要更新房间状态，
                    // 这正是它比 HTTP 轮询快的那部分价值
                    dispatch_live_events(&batch, &live_hook);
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
                    // 正常断开也按配置退避，别用 3 秒打死重连风暴
                    std::thread::sleep(retry);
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
mod cfg_tests {
    use super::*;

    /// 弹幕重连间隔默认 9000 毫秒（C# TimingDanmakuRetry），不是 3 秒
    #[test]
    fn default_retry_is_nine_seconds() {
        let d = DmCfg::default();
        assert_eq!(d.retry_ms, 9_000);
        assert!(!d.auth_with_streamer_uid, "默认用观众身份鉴权");
        assert_eq!(d.family, "Any", "默认不限制地址族");
        assert_eq!(d.transport, 3, "danmakuTransport 默认 3=Wss");
        assert!(d.on_live.is_none(), "默认不装状态回调");
    }

    /// 一批真实形态的消息里，只有状态机那几条该触发回调
    #[test]
    fn dispatches_only_state_events() {
        let got: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let g = got.clone();
        let hook = Some(DmLiveHook(std::sync::Arc::new(
            move |ev: &crate::dmlog::LiveEvent| {
                g.lock().unwrap().push(format!("{ev:?}"));
            },
        )));

        let batch = vec![
            // 普通弹幕、礼物：不该触发
            r#"{"cmd":"DANMU_MSG:4:0","info":[[1,1,25,16777215,1,0,0,"",0],"hi",[7,"A"]]}"#
                .to_string(),
            r#"{"cmd":"LIVE","roomid":1}"#.to_string(),
            r#"{"cmd":"ROOM_CHANGE","data":{"title":"新标题","area_name":"手游"}}"#.to_string(),
            r#"{"cmd":"SEND_GIFT","data":{"giftName":"辣条","num":1}}"#.to_string(),
            r#"{"cmd":"PREPARING","roomid":1}"#.to_string(),
        ];
        dispatch_live_events(&batch, &hook);

        let v = got.lock().unwrap().clone();
        assert_eq!(
            v.len(),
            3,
            "只该派发 LIVE / ROOM_CHANGE / PREPARING，实际 {v:?}"
        );
        assert!(v[0].contains("Start"), "{v:?}");
        assert!(
            v[1].contains("RoomChange") && v[1].contains("新标题"),
            "{v:?}"
        );
        assert!(v[2].contains("End"), "{v:?}");
    }

    #[test]
    fn no_hook_is_a_noop() {
        dispatch_live_events(&[r#"{"cmd":"LIVE","roomid":1}"#.to_string()], &None);
    }

    fn meta() -> RoomMeta {
        RoomMeta {
            room_id: 1,
            short_id: 0,
            name: "主播".into(),
            title: "标题".into(),
            area_parent: String::new(),
            area_child: String::new(),
            version: "test".into(),
        }
    }

    fn dm_json(text: &str, uname: &str) -> String {
        format!(
            r#"{{"cmd":"DANMU_MSG:4:0","info":[[1,1,25,16777215,1700000000000,0,"",0,0,0,0,"","",0,0,0],"{}",[7,"{}"]]}}"#,
            text, uname
        )
    }

    /// 空行 / 注释 / 写错的正则都要跳过：一条坏规则不能把整场弹幕录死
    #[test]
    fn filter_rules_skip_blank_comment_and_broken() {
        let r = compile_filters("\n   \n# 说明\n抽奖\n[坏正则\n礼物感谢");
        assert_eq!(r.len(), 2, "只该留下两条能编译的");
        assert!(r[0].is_match("xx抽奖xx"));
        assert!(r[1].is_match("礼物感谢老板"));
    }

    /// 命中的不进 XML，原样落到 dropped.jsonl；没命中的照常写
    #[test]
    fn filtered_danmaku_goes_to_dropped_file() {
        let dir = std::env::temp_dir().join(format!("rs_dm_filter_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let xml = dir.join("a.xml");

        let opts = WriteOpts {
            filter: compile_filters("抽奖"),
            ..Default::default()
        };
        let mut w = DmWriter::create(&xml, &meta(), opts).unwrap();

        assert!(
            !w.on_json(&dm_json("来抽奖了", "甲")),
            "命中过滤不该写主文件"
        );
        assert!(w.on_json(&dm_json("正常弹幕", "乙")), "没命中照常写");
        w.finish();

        let xml_text = std::fs::read_to_string(&xml).unwrap();
        assert!(xml_text.contains("正常弹幕"), "{xml_text}");
        assert!(
            !xml_text.contains("来抽奖了"),
            "被过滤的不该出现在 XML：{xml_text}"
        );

        let dropped = std::fs::read_to_string(dropped_path(&xml)).unwrap();
        assert!(dropped.contains("来抽奖了"), "{dropped}");
        assert!(!dropped.contains("正常弹幕"), "{dropped}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 没配规则时不该凭空多出一个 dropped.jsonl
    #[test]
    fn no_rules_means_no_dropped_file() {
        let dir = std::env::temp_dir().join(format!("rs_dm_nofilter_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let xml = dir.join("b.xml");

        let mut w = DmWriter::create(&xml, &meta(), WriteOpts::default()).unwrap();
        assert!(w.on_json(&dm_json("普通", "丙")));
        w.finish();

        assert!(!dropped_path(&xml).exists(), "没规则不该建 dropped 文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 换段时 reload 一次：新规则从下一段起生效，旧段保持原样
    #[test]
    fn reload_between_segments_switches_rules() {
        let dir = std::env::temp_dir().join(format!("rs_dm_reload_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 第一段：没规则，同一句话照写
        let mut cfg = DmCfg::default();
        cfg.filter_src = String::new();
        let sink = test_sink(&cfg);
        let a = dir.join("a.xml");
        sink.switch_to(&a, &meta()).unwrap();
        let noise = dm_json("我进来了", "鲨鲨泥");
        sink.push_json(&noise);
        sink.push_json(&dm_json("正常弹幕", "乙"));

        // 换段：规则按「昵称 文本」写，别按 JSON 的字段顺序写
        let mut cfg2 = DmCfg::default();
        cfg2.filter_src = "^鲨鲨泥 .*进来了".to_string();
        sink.reload(&cfg2);
        let b = dir.join("b.xml");
        sink.switch_to(&b, &meta()).unwrap(); // 这行顺手把 a 收尾
        sink.push_json(&noise);
        sink.push_json(&dm_json("正常弹幕", "乙"));
        // 再换一次空段，把 b 收干净
        sink.switch_to(&dir.join("c.xml"), &meta()).unwrap();

        let a_xml = std::fs::read_to_string(&a).unwrap();
        assert!(a_xml.contains("我进来了"), "旧段没规则，不该过滤：{a_xml}");
        assert!(!dropped_path(&a).exists(), "旧段没规则，不该凭空建 dropped");

        let b_xml = std::fs::read_to_string(&b).unwrap();
        assert!(!b_xml.contains("我进来了"), "新段该把目标弹幕滤掉：{b_xml}");
        assert!(b_xml.contains("正常弹幕"), "新段只该滤命中的：{b_xml}");
        let b_dropped = std::fs::read_to_string(dropped_path(&b)).unwrap();
        assert!(b_dropped.contains("我进来了"), "{b_dropped}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 过滤到底花多少：编译一次多久、每条多花多少。数值只打印，阈值放很宽防 CI 抖动
    #[test]
    fn filter_cost_is_negligible() {
        let src = "^鲨鲨泥 .*进来了\n抽奖\n# 说明行\n礼物感谢\n^签到$";
        let t0 = Instant::now();
        let filters = compile_filters(src);
        let compile_us = t0.elapsed().as_secs_f64() * 1e6;
        assert_eq!(filters.len(), 4, "注释行不该算规则");

        // 最坏情况：4 条规则全不命中，每条都要比完
        let probe = "路人甲 主播这波打得真好这波节奏太稳了";
        const N: u64 = 200_000;
        let t1 = Instant::now();
        for _ in 0..N {
            assert!(!filters.iter().any(|r| r.is_match(probe)));
        }
        let match_ns = t1.elapsed().as_secs_f64() * 1e9 / N as f64;

        // 整条路径：解 JSON + 匹配 + 拼 XML + 写缓冲
        let dir = std::env::temp_dir().join(format!("rs_dm_cost_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut w = DmWriter::create(
            &dir.join("p.xml"),
            &meta(),
            WriteOpts {
                filter: filters,
                ..Default::default()
            },
        )
        .unwrap();
        let body = dm_json("主播这波打得真好，节奏太稳了", "路人甲");
        const M: usize = 20_000;
        let t2 = Instant::now();
        for _ in 0..M {
            let _ = w.on_json(&body);
        }
        let full_ns = t2.elapsed().as_secs_f64() * 1e9 / M as f64;
        w.finish();

        // 对照组：同样的解析与落盘，只是没挂规则，算出过滤真正的增量
        let mut w0 = DmWriter::create(&dir.join("q.xml"), &meta(), WriteOpts::default()).unwrap();
        let t3 = Instant::now();
        for _ in 0..M {
            let _ = w0.on_json(&body);
        }
        let base_ns = t3.elapsed().as_secs_f64() * 1e9 / M as f64;
        w0.finish();
        println!(
            "过滤开销：编译 {compile_us:.1} µs/4 条；纯匹配 {match_ns:.0} ns/条；含解析与落盘 {full_ns:.0} ns/条（无过滤对照 {base_ns:.0}，增量 {:.0}）",
            full_ns - base_ns
        );
        let _ = std::fs::remove_dir_all(&dir);

        assert!(compile_us < 5_000.0, "编译 {compile_us} µs 太慢");
        assert!(match_ns < 20_000.0, "单条匹配 {match_ns} ns 太慢");
        assert!(full_ns < 200_000.0, "整条路径 {full_ns} ns 太慢");
    }
}
