//! rs-rec-core —— BililiveRecorder 录制核心的 Rust 骨架（阶段 A）
//!
//! 目标只有一个：**让现有的 RS录播姬 GUI 能原封不动地连上它**。
//! 所以这里不录任何东西，只做三件事：
//!   1. 按 C# 的启动参数约定启动：`run --bind <port> --config-override <file> <workdir>`
//!   2. 读工作目录下的 config.json，把房间列表读出来
//!   3. 实现 /api/* 那套 HTTP 接口，Room 结构字段跟 C# 完全一致
//!
//! 刻意不引入 axum/tokio：这个接口面很小，手写 HTTP 两百行就够，
//! 好处是编译几秒、二进制小、没有任何异步运行时的心智负担。

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

mod bili;
mod config_api;
mod danmaku;
mod dmlog;
mod flv;
mod hls;
mod postproc;
mod recorder;
mod session;
mod sha1;
mod tpl;
mod webhook;
mod ws;

// ---------------------------------------------------------------------------
// 跟 C# 对齐的数据结构
// ---------------------------------------------------------------------------

/// 进程启动时刻，给 /api/selftest 报运行时长
static START: OnceLock<Instant> = OnceLock::new();

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct IoStats {
    pub stream_host: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub duration: f64,
    pub network_bytes_downloaded: i64,
    pub network_mbps: f64,
    pub disk_write_duration: f64,
    pub disk_bytes_written: i64,
    #[serde(rename = "diskMBps")]
    pub disk_mbps: f64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RecordingStats {
    pub session_duration: f64,
    pub total_input_bytes: i64,
    pub total_output_bytes: i64,
    pub current_file_size: i64,
    pub session_max_timestamp: i64,
    pub file_max_timestamp: i64,
    pub added_duration: f64,
    pub passed_time: f64,
    pub duration_ratio: f64,
    pub input_video_bytes: i64,
    pub input_audio_bytes: i64,
    pub output_video_frames: i64,
    pub output_audio_frames: i64,
    pub output_video_bytes: i64,
    pub output_audio_bytes: i64,
    pub total_input_video_bytes: i64,
    pub total_input_audio_bytes: i64,
    pub total_output_video_frames: i64,
    pub total_output_audio_frames: i64,
    pub total_output_video_bytes: i64,
    pub total_output_audio_bytes: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Room {
    pub object_id: String,
    pub room_id: i64,
    pub auto_record: bool,
    pub short_id: i64,
    pub name: Option<String>,
    pub uid: i64,
    pub title: Option<String>,
    pub area_name_parent: Option<String>,
    pub area_name_child: Option<String>,
    pub recording: bool,
    pub streaming: bool,
    pub danmaku_connected: bool,
    pub auto_record_for_this_session: bool,
    pub recording_stats: RecordingStats,
    pub io_stats: IoStats,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub timestamp: String,
    pub level: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_id: Option<i64>,
}

// ---------------------------------------------------------------------------
// 运行时状态
// ---------------------------------------------------------------------------

/// config.json 里每个房间长这样：{"RoomId":{"HasValue":true,"Value":4493658},"AutoRecord":{...}}
#[derive(Debug, Deserialize)]
struct RawRoom {
    #[serde(rename = "RoomId")]
    room_id: RawOptional,
    #[serde(rename = "AutoRecord", default)]
    auto_record: Option<RawOptional>,
}

#[derive(Debug, Deserialize, Default)]
struct RawOptional {
    #[serde(rename = "HasValue", default)]
    has_value: bool,
    #[serde(rename = "Value", default)]
    value: serde_json::Value,
}

#[derive(Debug, Deserialize, Default)]
struct RawConfig {
    /// global 段交给 ConfigStore 解析（要处理 camelCase/PascalCase 两套键名）
    #[serde(default)]
    rooms: Vec<RawRoom>,
}

pub(crate) struct RoomState {
    pub room_id: i64,
    /// B 站真正在用的房间号。老房间号会被重定向（例如 6 → 7734200），
    /// 批量查开播状态只认真实号，否则永远查不到这个房间。
    pub real_id: i64,
    pub auto_record: bool,
    pub recording: bool,
    pub live_title: Option<String>,
    pub anchor_name: Option<String>,
    /// 来自 B 站的真实数据
    pub uid: i64,
    pub live_status: i64,
    pub area: String,
    /// 直播间封面 URL（saveStreamCover 用）
    pub cover: String,
    /// 录制会话
    pub rec_started: Option<Instant>,
    pub current_file: Option<PathBuf>,
    pub file_size: u64,
    pub total_bytes: u64,
    pub last_mbps: f64,
    /// 让录制线程停下来的开关
    pub stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 上一次轮询时标题是否被 titleFilterPatterns 命中
    /// （只用来避免每 5 秒重复刷同一条日志）
    pub title_blocked: bool,
    /// 弹幕连接此刻是否真的在收数据（给 /api/room 的 danmakuConnected 用）
    pub dm_connected: bool,
    /// 房间级配置覆盖（API 形态的 optionalXxx），当前只有 GUI 读写，录制暂未消费
    pub cfg: serde_json::Map<String, serde_json::Value>,
}

impl RoomState {
    pub(crate) fn new(room_id: i64, auto_record: bool) -> Self {
        Self {
            room_id,
            real_id: room_id,
            auto_record,
            recording: false,
            live_title: None,
            anchor_name: None,
            uid: 0,
            live_status: 0,
            area: String::new(),
            cover: String::new(),
            rec_started: None,
            current_file: None,
            file_size: 0,
            total_bytes: 0,
            last_mbps: 0.0,
            stop: None,
            title_blocked: false,
            dm_connected: false,
            cfg: serde_json::Map::new(),
        }
    }

    /// 房间级配置的 API 形态：裸 `autoRecord` + 13 个 optional 字段
    fn config_json(&self) -> serde_json::Value {
        let mut out = serde_json::Map::new();
        out.insert("autoRecord".to_string(), serde_json::json!(self.auto_record));
        for k in ROOM_OPTIONAL_KEYS {
            let node = self
                .cfg
                .get(*k)
                .cloned()
                .unwrap_or_else(|| serde_json::json!({ "hasValue": false, "value": null }));
            out.insert((*k).to_string(), node);
        }
        serde_json::Value::Object(out)
    }
}

/// 房间级可覆盖的字段，顺序和 C# 核心返回的一致
const ROOM_OPTIONAL_KEYS: &[&str] = &[
    "optionalRecordMode",
    "optionalCuttingMode",
    "optionalCuttingNumber",
    "optionalCuttingByTitle",
    "optionalRecordDanmaku",
    "optionalRecordDanmakuRaw",
    "optionalRecordDanmakuSuperChat",
    "optionalRecordDanmakuGift",
    "optionalRecordDanmakuGuard",
    "optionalSaveStreamCover",
    "optionalRecordingQuality",
    "optionalFlvProcessorSplitOnScriptTag",
    "optionalFlvProcessorDisableSplitOnH264AnnexB",
    "optionalTitleFilterPatterns",
];

pub(crate) struct App {
    pub workdir: PathBuf,
    pub rooms: Vec<RoomState>,
    /// 每段最长多少秒（None = 不切）
    pub cutting: crate::session::Limits,
    /// 弹幕录制配置（recordDanmaku* 那几项）
    pub dm_cfg: crate::dmlog::DmCfg,
    /// Webhook 发送器（V1 + V2），URL 为空时不启线程
    pub webhook: crate::webhook::Webhook,
    /// 录制后处理钩子（外部命令），模板为空时不启线程
    pub postproc: crate::postproc::PostProc,
    /// 全局配置（API 形态），分段改动由它落盘
    pub cfg: crate::config_api::ConfigStore,
    /// config.json 的实际路径，保存配置时写回这里
    pub config_path: PathBuf,
    logs: VecDeque<LogEntry>,
}

impl App {
    pub(crate) fn log(&mut self, level: &str, msg: impl Into<String>) {
        self.logs.push_back(LogEntry {
            timestamp: now_string(),
            level: level.to_string(),
            message: msg.into(),
            room_id: None,
        });
        while self.logs.len() > 500 {
            self.logs.pop_front();
        }
    }

    fn rooms_json(&self) -> Vec<Room> {
        self.rooms
            .iter()
            .map(|r| {
                let session = r.rec_started.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
                let stats = RecordingStats {
                    session_duration: session,
                    total_input_bytes: r.total_bytes as i64,
                    total_output_bytes: r.total_bytes as i64,
                    current_file_size: r.file_size as i64,
                    passed_time: session,
                    duration_ratio: if session > 0.0 { 1.0 } else { 0.0 },
                    ..Default::default()
                };
                let io = IoStats {
                    duration: session,
                    network_bytes_downloaded: r.total_bytes as i64,
                    network_mbps: r.last_mbps,
                    disk_bytes_written: r.total_bytes as i64,
                    disk_mbps: r.last_mbps,
                    start_time: None,
                    end_time: None,
                    stream_host: None,
                    disk_write_duration: 0.0,
                };
                Room {
                    object_id: r.room_id.to_string(),
                    room_id: r.room_id,
                    auto_record: r.auto_record,
                    short_id: 0,
                    name: r.anchor_name.clone(),
                    uid: r.uid,
                    title: r.live_title.clone(),
                    area_name_parent: None,
                    area_name_child: if r.area.is_empty() { None } else { Some(r.area.clone()) },
                    recording: r.recording,
                    streaming: r.live_status == 1,
                    danmaku_connected: r.dm_connected,
                    auto_record_for_this_session: r.auto_record,
                    recording_stats: stats,
                    io_stats: io,
                }
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return;
    }

    // 探针模式：不改任何配置、不碰任何进程，只是问一句某个核心现在什么状态
    //   rs-rec-core.exe probe http://localhost:7670
    if args.first().map(|s| s.as_str()) == Some("probe") {
        let url = args.get(1).cloned().unwrap_or_else(|| "http://localhost:7670".to_string());
        match probe(&url) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("探针失败: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }

    // B 站接口自检：rs-rec-core.exe bili 1743783069,26481217
    if args.first().map(|s| s.as_str()) == Some("bili") {
        let ids: Vec<i64> = args
            .get(1)
            .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
            .unwrap_or_default();
        if ids.is_empty() {
            eprintln!("用法: rs-rec-core bili <roomId>[,<roomId>...]");
            std::process::exit(2);
        }
        cli_bili(&ids);
        return;
    }

    // 拉一段真实流存盘：rs-rec-core.exe pull 1743783069 6 [输出路径]
    if args.first().map(|s| s.as_str()) == Some("pull") {
        let Some(room) = args.get(1).and_then(|s| s.parse::<i64>().ok()) else {
            eprintln!("用法: rs-rec-core pull <roomId> [秒数] [输出路径]");
            std::process::exit(2);
        };
        let secs = args.get(2).and_then(|s| s.parse::<f64>().ok()).unwrap_or(6.0);
        let out = args.get(3).cloned().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("rs_pull_{}.flv", room)).to_string_lossy().to_string()
        });
        cli_pull(room, secs, PathBuf::from(out));
        return;
    }

    // 直接喂一个 m3u8 给 HLS 引擎跑一段，用来单独压测 HLS 轮询（不碰房间配置、不碰生产过程）
    //   rs-rec-core.exe hls "<m3u8 url>" 30 [输出路径]
    if args.first().map(|s| s.as_str()) == Some("hls") {
        let Some(url) = args.get(1).cloned() else {
            eprintln!("用法: rs-rec-core hls <m3u8 url> [秒数] [输出路径]");
            std::process::exit(2);
        };
        let secs = args.get(2).and_then(|s| s.parse::<f64>().ok()).unwrap_or(20.0);
        let out = args.get(3).cloned().unwrap_or_else(|| {
            std::env::temp_dir()
                .join("rs_hls_test.mp4")
                .to_string_lossy()
                .to_string()
        });
        cli_hls(&url, secs, PathBuf::from(out));
        return;
    }

    // 弹幕探针：rs-rec-core.exe danmaku <roomId> [秒数] [输出xml]
    if args.first().map(|s| s.as_str()) == Some("danmaku") {
        let Some(room) = args.get(1).and_then(|s| s.parse::<i64>().ok()) else {
            eprintln!("用法: rs-rec-core danmaku <roomId> [秒数] [输出xml]");
            std::process::exit(2);
        };
        let secs = args.get(2).and_then(|s| s.parse::<f64>().ok()).unwrap_or(15.0);
        let out = args.get(3).map(PathBuf::from);
        cli_danmaku(room, secs, out);
        return;
    }

    // 兼容 C# 的调用方式：run --bind <port> --config-override <file> <workdir>
    let mut port: u16 = 7671;
    let mut config_override: Option<PathBuf> = None;
    let mut workdir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "run" => {}
            "--bind" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    port = v.rsplit(':').next().unwrap_or(v).parse().unwrap_or(port);
                }
            }
            "--config-override" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    config_override = Some(PathBuf::from(v));
                }
            }
            other if !other.starts_with('-') => {
                workdir = Some(PathBuf::from(other));
            }
            _ => {}
        }
        i += 1;
    }

    let workdir = workdir.unwrap_or_else(|| PathBuf::from("."));
    START.get_or_init(Instant::now);
    let config_path = config_override
        .filter(|p| p.exists())
        .unwrap_or_else(|| workdir.join("config.json"));

    let mut app = App {
        workdir: workdir.clone(),
        rooms: Vec::new(),
        cutting: crate::session::Limits::default(),
        dm_cfg: crate::dmlog::DmCfg::default(),
        webhook: crate::webhook::Webhook::new("", "", std::sync::Arc::new(|_m: String| {})),
        postproc: crate::postproc::PostProc::new("", std::sync::Arc::new(|_m: String| {})),
        cfg: crate::config_api::ConfigStore::new(),
        config_path: config_path.clone(),
        logs: VecDeque::new(),
    };

    match load_rooms(&config_path) {
        Ok((rooms, store)) => {
            let mut cutting = store.cutting_limits();
            // 测试开关：把分段阈值压到几秒/几百 KB，才能在几十秒内验证"到点换文件"
            if let Ok(s) = std::env::var("RS_CUTTING_SECS") {
                if let Ok(v) = s.parse::<u64>() {
                    if v > 0 {
                        cutting.max_secs = Some(v as f64);
                    }
                }
            }
            if let Ok(s) = std::env::var("RS_CUTTING_BYTES") {
                if let Ok(v) = s.parse::<u64>() {
                    if v > 0 {
                        cutting.max_bytes = Some(v);
                    }
                }
            }
            app.log(
                "Info",
                format!(
                    "从 {} 读到 {} 个房间，分段策略：{}",
                    config_path.display(),
                    rooms.len(),
                    describe_limits(&cutting)
                ),
            );
            app.rooms = rooms;
            app.cutting = cutting;

            // 弹幕：默认不录（与 C# 的 /api/config/default 一致），要在 GUI 里勾
            app.dm_cfg = dm_cfg_from(&store);
            if app.dm_cfg.enabled {
                let with_cookie = !app.dm_cfg.cookie.trim().is_empty();
                app.log(
                    "Info",
                    format!(
                        "弹幕录制已开启（{}，SC={} 礼物={} 上舰={}，{} 条刷盘一次，原始 JSON={}）",
                        if with_cookie {
                            "带 cookie，可显示真实昵称"
                        } else {
                            "无 cookie，昵称会被打码"
                        },
                        app.dm_cfg.super_chat,
                        app.dm_cfg.gift,
                        app.dm_cfg.guard,
                        app.dm_cfg.flush,
                        if app.dm_cfg.raw { "开" } else { "关" }
                    ),
                );
            }
            if store.bool_opt("saveStreamCover") {
                app.log("Info", "开录时会同时保存直播间封面（同名 .cover.jpg）");
            }

            app.cfg = store;
        }
        Err(e) => {
            app.log("Error", format!("读配置失败 {}: {}", config_path.display(), e));
        }
    }
    app.log("Info", format!("rs-rec-core {} 已监听 127.0.0.1:{}，工作目录 {}", env!("CARGO_PKG_VERSION"), port, workdir.display()));

    let state = Arc::new(Mutex::new(app));

    // Webhook：URL 取自 global 配置。发送线程要能写日志，所以等 state 建好再构造。
    {
        let (v1, v2) = {
            let a = state.lock().unwrap();
            (
                a.cfg.str_opt("webHookUrls"),
                a.cfg.str_opt("webHookUrlsV2"),
            )
        };
        let lg = {
            let core = state.clone();
            Arc::new(move |m: String| {
                if let Ok(mut a) = core.lock() {
                    a.log("Warn", m);
                }
            }) as Arc<dyn Fn(String) + Send + Sync>
        };
        let hook = crate::webhook::Webhook::new(&v1, &v2, lg);
        let tpl = {
            let a = state.lock().unwrap();
            a.cfg.str_opt("postProcessCommand")
        };
        let lg2 = {
            let core = state.clone();
            Arc::new(move |m: String| {
                if let Ok(mut a) = core.lock() {
                    a.log("Info", m);
                }
            }) as Arc<dyn Fn(String) + Send + Sync>
        };
        let pp = crate::postproc::PostProc::new(&tpl, lg2);
        let mut a = state.lock().unwrap();
        let (n1, n2) = hook.counts();
        if n1 > 0 || n2 > 0 {
            a.log(
                "Info",
                format!("Webhook 已启用：V1 {} 个地址 / V2 {} 个地址", n1, n2),
            );
        }
        if pp.enabled() {
            a.log("Info", format!("录制后处理已启用：{}", pp.cmd_preview()));
        }
        a.webhook = hook;
        a.postproc = pp;
    }

    recorder::spawn(state.clone());
    serve(state, port);
}

/// 从全局配置拼出弹幕录制参数（启动时和保存配置时共用，避免两处漂移）
fn dm_cfg_from(store: &crate::config_api::ConfigStore) -> crate::dmlog::DmCfg {
    crate::dmlog::DmCfg {
        enabled: store.bool_opt("recordDanmaku"),
        super_chat: store.bool_opt("recordDanmakuSuperChat"),
        gift: store.bool_opt("recordDanmakuGift"),
        guard: store.bool_opt("recordDanmakuGuard"),
        flush: store.i64_opt("recordDanmakuFlushInterval").clamp(1, 10000) as u32,
        raw: store.bool_opt("recordDanmakuRaw"),
        cookie: store.str_opt("cookie"),
    }
}

fn describe_limits(l: &crate::session::Limits) -> String {
    let secs = l.max_secs.map(|s| {
        let s = s as u64;
        if s % 60 == 0 {
            format!("{} 分钟", s / 60)
        } else {
            format!("{} 秒", s)
        }
    });
    let bytes = l
        .max_bytes
        .map(|b| format!("{:.0} MiB", b as f64 / 1_048_576.0));
    match (secs, bytes) {
        (None, None) => "不切分".to_string(),
        (Some(s), None) => format!("每 {}切一片", s),
        (None, Some(b)) => format!("每 {} 切一片", b),
        (Some(s), Some(b)) => format!("每 {} 或 {} 切一片", s, b),
    }
}

fn load_rooms(path: &Path) -> Result<(Vec<RoomState>, crate::config_api::ConfigStore), String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let root: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let cfg: RawConfig = serde_json::from_str(&text).map_err(|e| e.to_string())?;

    // 分段策略统一由 ConfigStore 算：CuttingMode 0=禁用 1=按时间(分钟) 2=按大小(MiB)
    let store = crate::config_api::ConfigStore::from_root(&root);

    let mut out = Vec::new();
    for r in cfg.rooms {
        if !r.room_id.has_value {
            continue;
        }
        let Some(id) = r.room_id.value.as_i64() else { continue };
        let auto_record = r
            .auto_record
            .map(|a| a.has_value && a.value.as_bool().unwrap_or(false))
            .unwrap_or(false);
        out.push(RoomState::new(id, auto_record));
    }
    Ok((out, store))
}

fn now_string() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    format!("{:02}:{:02}:{:02}", h, m, s)
}

// ---------------------------------------------------------------------------
// 极简 HTTP/1.1
// ---------------------------------------------------------------------------

fn serve(state: Arc<Mutex<App>>, port: u16) {
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("绑定 127.0.0.1:{} 失败: {}", port, e);
            std::process::exit(1);
        }
    };
    for conn in listener.incoming() {
        match conn {
            Ok(s) => {
                let st = state.clone();
                std::thread::spawn(move || {
                    let _ = handle(s, st);
                });
            }
            Err(_) => continue,
        }
    }
}

fn handle(mut stream: TcpStream, state: Arc<Mutex<App>>) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];

    // 读到头部结束
    let header_end = loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_path = parts.next().unwrap_or("/").to_string();
    let path = raw_path.split('?').next().unwrap_or("/").to_string();

    let mut content_length = 0usize;
    for line in lines {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }

    let (status, payload) = route(&method, &path, &body, &state);

    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n{}",
        status,
        status_text(status),
        payload.as_bytes().len(),
        payload
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

// ---------------------------------------------------------------------------
// 路由
// ---------------------------------------------------------------------------

fn route(method: &str, path: &str, body: &[u8], state: &Arc<Mutex<App>>) -> (u16, String) {
    let segs: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();

    match (method, segs.as_slice()) {
        // 字段名对齐 C# 核心（Nerdbank.GitVersioning 的那套）。
        // GUI 只判 HTTP 200，但探针和脚本会挑 fullSemVer / informationalVersion 读。
        ("GET", ["api", "version"]) => {
            let v = env!("CARGO_PKG_VERSION");
            let mut parts = v.split('.');
            let major = parts.next().unwrap_or("0");
            let minor = parts.next().unwrap_or("0");
            let patch = parts.next().unwrap_or("0");
            (200, json(&serde_json::json!({
                "major": major,
                "minor": minor,
                "patch": patch,
                "semVer": v,
                "fullSemVer": v,
                "informationalVersion": format!("rs-rec-core {}", v),
                "assemblySemVer": format!("{}.0", v),
                // 自带字段：一眼能分清是 C# 核心还是 Rust 核心
                "version": v,
                "kind": "rs-rec-core"
            })))
        }

        // 专给探针/验收用：一眼看出这个核心到底在干什么，且只读
        ("GET", ["api", "selftest"]) => {
            let app = state.lock().unwrap();
            let uptime = START.get().map(|s| s.elapsed().as_secs()).unwrap_or(0);
            (200, json(&serde_json::json!({
                "kind": "rs-rec-core-skeleton",
                "version": env!("CARGO_PKG_VERSION"),
                "workdir": app.workdir.to_string_lossy(),
                "roomCount": app.rooms.len(),
                "recordingCount": app.rooms.iter().filter(|r| r.recording).count(),
                "downloadsAnyStream": true,
                "uptimeSecs": uptime,
                "note": "真录制核心：会下载正在录的流，别再把它当骨架"
            })))
        }

        ("GET", ["api", "room"]) => {
            let app = state.lock().unwrap();
            (200, json(&app.rooms_json()))
        }

        ("POST", ["api", "room"]) => {
            #[derive(Deserialize)]
            struct AddBody {
                #[serde(rename = "roomId")]
                room_id: i64,
                #[serde(rename = "autoRecord", default)]
                auto_record: bool,
            }
            match serde_json::from_slice::<AddBody>(body) {
                Ok(b) => {
                    let mut app = state.lock().unwrap();
                    // GUI 每次启动都会把房间重新 POST 一遍，已存在的要跟着更新开关
                    if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == b.room_id) {
                        // 从"开"改成"关"时立刻掐流，别等到下一轮轮询
                        if r.auto_record && !b.auto_record {
                            if let Some(s) = r.stop.take() {
                                s.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                        r.auto_record = b.auto_record;
                    } else {
                        app.rooms.push(RoomState::new(b.room_id, b.auto_record));
                    }
                    app.log("Info", format!("添加房间 {}", b.room_id));
                    // 立刻落盘：只改内存的话，GUI 重启后房间就没了
                    let path = app.config_path.clone();
                    let list = app.rooms.iter().map(|r| (r.room_id, r.auto_record)).collect::<Vec<_>>();
                    if let Err(e) = crate::config_api::save_rooms(&path, &list) {
                        app.log("Warn", format!("房间列表写回失败：{}", e));
                    }
                    (200, json(&serde_json::json!({})))
                }
                Err(e) => (400, json(&serde_json::json!({ "error": e.to_string() }))),
            }
        }

        ("DELETE", ["api", "room", key]) => {
            let id: i64 = key.parse().unwrap_or(0);
            let mut app = state.lock().unwrap();
            app.rooms.retain(|r| r.room_id != id && r.room_id.to_string() != *key);
            app.log("Info", format!("删除房间 {}", key));
            let path = app.config_path.clone();
            let list = app.rooms.iter().map(|r| (r.room_id, r.auto_record)).collect::<Vec<_>>();
            if let Err(e) = crate::config_api::save_rooms(&path, &list) {
                app.log("Warn", format!("房间列表写回失败：{}", e));
            }
            (200, json(&serde_json::json!({})))
        }

        // 房间级配置必须排在通配的 {action} 前面，否则 POST .../config 会被当成动作吃掉
        ("GET", ["api", "room", key, "config"]) => {
            let app = state.lock().unwrap();
            match app.rooms.iter().find(|r| r.room_id.to_string() == *key) {
                Some(r) => (200, json(&r.config_json())),
                None => (404, json(&serde_json::json!({ "error": "room not found", "key": key }))),
            }
        }
        ("POST", ["api", "room", key, "config"]) => {
            let patch: serde_json::Value =
                serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
            let mut app = state.lock().unwrap();
            let mut resp = serde_json::json!({});
            let mut found = false;
            if let Some(room) = app.rooms.iter_mut().find(|r| r.room_id.to_string() == *key) {
                found = true;
                if let Some(obj) = patch.as_object() {
                    // autoRecord 是裸 bool，不走 hasValue 包装
                    if let Some(b) = obj.get("autoRecord").and_then(|v| v.as_bool()) {
                        if room.auto_record && !b {
                            if let Some(s) = room.stop.take() {
                                s.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                        room.auto_record = b;
                    }
                    for (k, v) in obj {
                        if k.starts_with("optional") {
                            let has_value =
                                v.get("hasValue").and_then(|x| x.as_bool()).unwrap_or(false);
                            let value = v.get("value").cloned().unwrap_or(serde_json::Value::Null);
                            room.cfg.insert(
                                k.clone(),
                                serde_json::json!({ "hasValue": has_value, "value": value }),
                            );
                        }
                    }
                }
                resp = room.config_json();
            }
            app.log("Info", format!("房间 {} 配置已更新", key));
            if found {
                // autoRecord 变了要落盘，否则重启后开关状态回退
                let path = app.config_path.clone();
                let list = app.rooms.iter().map(|r| (r.room_id, r.auto_record)).collect::<Vec<_>>();
                if let Err(e) = crate::config_api::save_rooms(&path, &list) {
                    app.log("Warn", format!("房间列表写回失败：{}", e));
                }
                (200, json(&resp))
            } else {
                (404, json(&serde_json::json!({ "error": "room not found", "key": key })))
            }
        }

        ("POST", ["api", "room", key, action]) => {
            let mut app = state.lock().unwrap();
            if let Some(room) = app.rooms.iter_mut().find(|r| r.room_id.to_string() == *key) {
                match *action {
                    "start" => room.auto_record = true,
                    "stop" => {
                        room.auto_record = false;
                        // 立刻掐流
                        if let Some(s) = room.stop.take() {
                            s.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        room.recording = false;
                    }
                    _ => {}
                }
            }
            app.log("Info", format!("房间 {} 执行 {}", key, action));
            // 启停会改 auto_record，跟着落盘
            let path = app.config_path.clone();
            let list = app.rooms.iter().map(|r| (r.room_id, r.auto_record)).collect::<Vec<_>>();
            if let Err(e) = crate::config_api::save_rooms(&path, &list) {
                app.log("Warn", format!("房间列表写回失败：{}", e));
            }
            (200, json(&serde_json::json!({})))
        }

        ("GET", ["api", "log", "fetch"]) => {
            let app = state.lock().unwrap();
            let entries: Vec<&LogEntry> = app.logs.iter().collect();
            (200, json(&entries))
        }

        ("GET", ["api", "misc", "workDirectory"]) => {
            let app = state.lock().unwrap();
            (200, json(&app.workdir.to_string_lossy()))
        }

        ("GET", ["api", "config", "global"]) => {
            let app = state.lock().unwrap();
            (200, json(&app.cfg.api_view()))
        }

        ("POST", ["api", "config", "global"]) => {
            let patch: serde_json::Value =
                serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
            let mut app = state.lock().unwrap();
            app.cfg.patch(&patch);
            // 分段策略要立刻生效，别等重启
            app.cutting = app.cfg.cutting_limits();
            // 弹幕同理：GUI 里刚勾上的开关、刚填的 cookie，下一轮录制就该用上
            let dm = dm_cfg_from(&app.cfg);
            app.dm_cfg = dm;
            let desc = describe_limits(&app.cutting);
            let dm_desc = if app.dm_cfg.enabled {
                format!(
                    "弹幕开启（SC={} 礼物={} 上舰={}，{}）",
                    app.dm_cfg.super_chat,
                    app.dm_cfg.gift,
                    app.dm_cfg.guard,
                    if app.dm_cfg.cookie.trim().is_empty() {
                        "无 cookie，昵称会打码"
                    } else {
                        "带 cookie"
                    }
                )
            } else {
                "弹幕关闭".to_string()
            };
            let path = app.config_path.clone();
            let save = app.cfg.save_to(&path);
            app.log(
                "Info",
                match &save {
                    Ok(()) => format!("全局配置已保存，分段策略：{}，{}", desc, dm_desc),
                    Err(e) => format!("全局配置已生效，但写回磁盘失败：{}", e),
                },
            );
            (200, json(&app.cfg.api_view()))
        }

        ("GET", ["api", "config", "default"]) => (200, json(&crate::config_api::defaults())),

        ("POST", ["api", "misc", "generateFileName"]) => {
            // 官方响应形状是 { status, relativePath, errorMessage }。
            // 之前这里回的是 { ok, message }，GUI 的「用示例数据测试」按钮因此永远判失败。
            #[derive(Deserialize, Default)]
            #[serde(default)]
            struct Ctx {
                #[serde(rename = "roomId")]
                room_id: i64,
                name: String,
                title: String,
                #[serde(rename = "areaParent")]
                area_parent: String,
                #[serde(rename = "areaChild")]
                area_child: String,
                #[serde(rename = "sessionTimestamp")]
                session_timestamp: String,
            }
            #[derive(Deserialize, Default)]
            #[serde(default)]
            struct Req {
                template: String,
                context: Ctx,
            }
            let req: Req = serde_json::from_slice(body).unwrap_or_default();

            let tpl_text = if req.template.trim().is_empty() {
                crate::tpl::DEFAULT_TEMPLATE.to_string()
            } else {
                req.template.trim().to_string()
            };
            let ts = if req.context.session_timestamp.trim().is_empty() {
                crate::tpl::now_stamp()
            } else {
                req.context.session_timestamp.clone()
            };
            let pick = |v: &str, d: &str| if v.trim().is_empty() { d.to_string() } else { v.to_string() };
            let vars = crate::tpl::Vars::new(
                if req.context.room_id > 0 { req.context.room_id } else { 4493658 },
                &pick(&req.context.name, "测试主播"),
                &pick(&req.context.title, "测试直播标题"),
                &pick(&req.context.area_parent, "虚拟主播"),
                &pick(&req.context.area_child, "日常"),
                &ts,
            );
            match crate::tpl::render(&tpl_text, &vars).and_then(|r| crate::tpl::to_segments(&r.text)) {
                Ok(segs) => (
                    200,
                    json(&serde_json::json!({
                        "status": 0,
                        "relativePath": segs.join("/"),
                        "errorMessage": ""
                    })),
                ),
                Err(e) => (
                    200,
                    json(&serde_json::json!({
                        "status": 1,
                        "relativePath": "",
                        "errorMessage": e
                    })),
                ),
            }
        }

        ("OPTIONS", _) => (204, String::new()),

        _ => (404, json(&serde_json::json!({ "error": "not found", "path": path }))),
    }
}

fn json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string())
}

// ---------------------------------------------------------------------------
// 探针：问一个正在跑的核心"你现在什么样"，只读，不改变任何东西
// ---------------------------------------------------------------------------

struct Target {
    host: String,
    port: u16,
    label: String,
}

fn parse_url(url: &str) -> Result<Target, String> {
    let rest = url.trim().trim_end_matches('/');
    let rest = rest.strip_prefix("http://").unwrap_or(rest);
    let (hostpart, _) = match rest.split_once('/') {
        Some((h, p)) => (h, p),
        None => (rest, ""),
    };
    let (host, port) = match hostpart.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| format!("端口不合法: {p}"))?),
        None => (hostpart.to_string(), 80),
    };
    if host.is_empty() {
        return Err("地址里没有主机名".to_string());
    }
    // localhost 在 Windows 上会先解析到 ::1，而核心只监听 127.0.0.1，
    // 那样每次都要等一次连接被拒。直接钉死到 IPv4，探针才够快。
    let host = if host.eq_ignore_ascii_case("localhost") { "127.0.0.1".to_string() } else { host };
    let label = format!("http://{}:{}", if host == "127.0.0.1" { "localhost" } else { &host }, port);
    Ok(Target { host, port, label })
}

/// 极简 HTTP/1.1 GET，够用就行：自己发请求、自己拆响应，连 chunked 都顺手处理了
fn http_get(t: &Target, path: &str) -> Result<(u16, String), String> {
    let addr = format!("{}:{}", t.host, t.port);
    let mut stream = TcpStream::connect(&addr).map_err(|e| format!("连不上 {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .ok();
    stream
        .set_write_timeout(Some(std::time::Duration::from_secs(3)))
        .ok();

    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        path, addr
    );
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    stream.flush().ok();

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > 32 * 1024 * 1024 {
                    break;
                }
            }
            Err(e) => {
                if raw.is_empty() {
                    return Err(e.to_string());
                }
                break;
            }
        }
    }

    let split = find_subsequence(&raw, b"\r\n\r\n").ok_or("响应里没有头部结束标记")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut body = raw[split + 4..].to_vec();

    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let mut chunked = false;
    for line in head.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("transfer-encoding:") {
            if v.contains("chunked") {
                chunked = true;
            }
        }
    }
    if chunked {
        body = dechunk(&body);
    }

    Ok((status, String::from_utf8_lossy(&body).to_string()))
}

fn dechunk(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let Some(pos) = find_subsequence(&data[i..], b"\r\n") else { break };
        let size_line = String::from_utf8_lossy(&data[i..i + pos]).to_string();
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = match usize::from_str_radix(size_hex, 16) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let start = i + pos + 2;
        if start + size > data.len() {
            out.extend_from_slice(&data[start..]);
            break;
        }
        out.extend_from_slice(&data[start..start + size]);
        i = start + size + 2;
    }
    out
}

fn probe(url: &str) -> Result<(), String> {
    let t = parse_url(url)?;
    let t0 = Instant::now();

    let (vcode, vbody) = http_get(&t, "/api/version")?;
    let ms = t0.elapsed().as_millis();
    if vcode != 200 {
        return Err(format!("{} 返回 HTTP {}（不是录制核心？）", t.label, vcode));
    }
    let ver = serde_json::from_str::<serde_json::Value>(&vbody).unwrap_or(serde_json::Value::Null);
    // C# 那边回的是 GitVersion 的整个对象，Rust 骨架回的是 {version, kind}
    let version_text = ["version", "fullSemVer", "informationalVersion", "semVer"]
        .iter()
        .find_map(|k| ver.get(*k).and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| vbody.trim().trim_matches('"').to_string());
    let kind = ver.get("kind").and_then(|v| v.as_str()).unwrap_or("bililive-recorder (C#)");

    println!("核心      {}", t.label);
    println!("版本      {}  ({})", version_text, kind);
    println!("响应      {} ms", ms);

    if let Ok((_, wd)) = http_get(&t, "/api/misc/workDirectory") {
        // 回的是 JSON 字符串，反序列化一次才能把 \\ 还原成 \
        let wd = serde_json::from_str::<String>(&wd)
            .unwrap_or_else(|_| wd.trim().trim_matches('"').to_string());
        println!("工作目录  {}", wd);
    }

    let (rcode, rbody) = http_get(&t, "/api/room")?;
    if rcode != 200 {
        return Err(format!("/api/room 返回 HTTP {}", rcode));
    }
    let rooms: Vec<serde_json::Value> = serde_json::from_str(&rbody)
        .map_err(|e| format!("/api/room 不是数组: {e}"))?;

    println!("房间数    {}", rooms.len());
    if rooms.is_empty() {
        return Ok(());
    }

    println!();
    println!(
        "{} {} {} {} {} {}",
        pad("roomId", 12),
        pad("自动录", 8),
        pad("录制中", 8),
        pad("开播", 6),
        pad("主播", 20),
        "标题"
    );
    println!("{}", "-".repeat(100));
    for r in &rooms {
        let id = r.get("roomId").and_then(|v| v.as_i64()).unwrap_or(0);
        let auto = r.get("autoRecord").and_then(|v| v.as_bool()).unwrap_or(false);
        let rec = r.get("recording").and_then(|v| v.as_bool()).unwrap_or(false);
        let live = r.get("streaming").and_then(|v| v.as_bool()).unwrap_or(false);
        let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("-");
        let title = r.get("title").and_then(|v| v.as_str()).unwrap_or("");
        println!(
            "{} {} {} {} {} {}",
            pad(&id.to_string(), 12),
            pad(if auto { "是" } else { "否" }, 8),
            pad(if rec { "是" } else { "否" }, 8),
            pad(if live { "是" } else { "否" }, 6),
            pad(&truncate(name, 9), 20),
            truncate(title, 30)
        );
    }

    // 优先看正在录的那个房间，统计字段才有内容
    let sample = rooms
        .iter()
        .find(|r| r.get("recording").and_then(|v| v.as_bool()).unwrap_or(false))
        .or_else(|| rooms.first());
    if let Some(s) = sample.and_then(|r| r.get("recordingStats")) {
        let keys = ["sessionDuration", "totalInputBytes", "currentFileSize", "addedDuration", "passedTime", "durationRatio"];
        let filled: Vec<String> = keys
            .iter()
            .map(|k| format!("{}={}", k, s.get(*k).map(|v| v.to_string()).unwrap_or_else(|| "缺".into())))
            .collect();
        println!();
        println!("录制统计  {}", filled.join("  "));
    }
    Ok(())
}

/// 按终端显示宽度补齐（中文算 2 格），否则表格会歪
fn pad(s: &str, width: usize) -> String {
    let w: usize = s.chars().map(display_width).sum();
    let mut out = s.to_string();
    for _ in w..width {
        out.push(' ');
    }
    out
}

fn display_width(c: char) -> usize {
    if (c as u32) >= 0x2E80 {
        2
    } else {
        1
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        format!("{}…", chars[..max_chars].iter().collect::<String>())
    }
}

// ---------------------------------------------------------------------------
// 命令行：bili / pull
// ---------------------------------------------------------------------------

fn cli_bili(ids: &[i64]) {
    let c = bili::client();
    match bili::room_base_info(&c, ids) {
        Ok(rooms) => {
            for r in rooms {
                println!("房间 {}  {} · {}", r.room_id, r.uname, r.title);
                println!(
                    "  状态    {}{}",
                    if r.live_status == 1 { "直播中" } else { "未开播" },
                    if r.live_time.is_empty() { String::new() } else { format!("  开播于 {}", r.live_time) }
                );
                println!("  分区    {}/{}", r.parent_area_name, r.area_name);
                println!("  主播uid {}", r.uid);
            }
        }
        Err(e) => {
            eprintln!("查房间信息失败: {}", e);
            std::process::exit(1);
        }
    }
    println!();
    for id in ids {
        match bili::play_url(&c, *id) {
            Ok(Some(p)) => println!(
                "房间 {}  流  {}/{}  qn={}  线路 {}",
                id,
                p.format,
                p.codec,
                p.qn,
                p.host.trim_start_matches("https://").split('/').next().unwrap_or("")
            ),
            Ok(None) => println!("房间 {}  没开播，没有流", id),
            Err(e) => println!("房间 {}  取流地址失败: {}", id, e),
        }
    }
}

/// 弹幕探针：连上房间的弹幕服务器，可选把弹幕写成 XML。
/// 不写配置、不碰录制进程，纯诊断 / 验证。
fn cli_danmaku(room: i64, secs: f64, out: Option<PathBuf>) {
    let c = bili::client();
    // cookie 走环境变量：探针要能验证登录态下的真实昵称/uid，
    // 又不该把凭据塞进命令行参数（会进历史记录）。
    let cookie = std::env::var("RS_DANMAKU_COOKIE").unwrap_or_default();
    if cookie.trim().is_empty() {
        println!("提示: 未设置 RS_DANMAKU_COOKIE，昵称会打码、uid 为 0");
    } else {
        println!("已带 cookie 连接（{} 字符）", cookie.trim().chars().count());
    }
    println!("房间 {room} 取弹幕服务器...");
    let mut conn = match danmaku::DanmakuConn::connect_with_cookie(
        &c,
        danmaku::DEFAULT_API_HOST,
        room,
        "",
        bili::UA,
        &cookie,
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("连接失败: {e}");
            std::process::exit(1);
        }
    };
    println!("已连上 {}:{}", conn.ws_host(), conn.ws_port());

    // 房间信息只用于 XML 头部，拿不到也不影响收弹幕
    let base = bili::room_base_info(&c, &[room]).ok().and_then(|v| v.into_iter().next());
    let mut writer = match &out {
        Some(p) => {
            let meta = dmlog::RoomMeta {
                room_id: room,
                short_id: base.as_ref().map(|b| b.room_id).unwrap_or(room),
                name: base.as_ref().map(|b| b.uname.clone()).unwrap_or_default(),
                title: base.as_ref().map(|b| b.title.clone()).unwrap_or_default(),
                area_parent: base
                    .as_ref()
                    .map(|b| b.parent_area_name.clone())
                    .unwrap_or_default(),
                area_child: base.as_ref().map(|b| b.area_name.clone()).unwrap_or_default(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            };
            match dmlog::DmWriter::create(p, &meta, dmlog::WriteOpts::default()) {
                Ok(w) => {
                    println!("弹幕写入 {}", p.display());
                    Some(w)
                }
                Err(e) => {
                    eprintln!("创建弹幕文件失败: {e}");
                    None
                }
            }
        }
        None => None,
    };

    println!("开始收 {} 秒...", secs);
    let deadline = Instant::now() + Duration::from_secs_f64(secs.max(1.0));
    let mut counts: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    let mut samples: Vec<String> = Vec::new();
    let mut gift_samples: Vec<String> = Vec::new();

    while Instant::now() < deadline {
        let mut cmds: Vec<String> = Vec::new();
        let mut sample_out: Vec<String> = Vec::new();
        let mut gift_out: Vec<String> = Vec::new();
        let r = conn.pump(Duration::from_millis(500), &mut |json: &str| {
            if let Some(w) = writer.as_mut() {
                w.on_json(json);
            }
            let v = serde_json::from_str::<serde_json::Value>(json).ok();
            let raw_cmd = v
                .as_ref()
                .and_then(|v| v.get("cmd").and_then(|x| x.as_str()))
                .unwrap_or("?")
                .to_string();
            let cmd = raw_cmd
                .split(':')
                .next()
                .unwrap_or(raw_cmd.as_str())
                .to_string();
            if samples.len() + sample_out.len() < 3 && cmd == "DANMU_MSG" {
                // 聊天类消息完整打出来：uid 来源字段要能看清原始结构
                sample_out.push(json.to_string());
            }
            // 礼物/上舰类：这些是 protobuf（base64），要拿到原文才能逆推字段号
            let giftish = raw_cmd.contains("GIFT")
                || raw_cmd.contains("GUARD")
                || raw_cmd.contains("SUPER_CHAT");
            if giftish && gift_samples.len() + gift_out.len() < 6 {
                gift_out.push(json.to_string());
            }
            cmds.push(cmd);
        });
        samples.extend(sample_out);
        gift_samples.extend(gift_out);
        if let Err(e) = r {
            eprintln!("收包中断: {e}");
            break;
        }
        for cmd in cmds {
            *counts.entry(cmd).or_insert(0) += 1;
        }
    }

    let s = conn.stats.clone();
    conn.close();

    println!(
        "收到消息 {} 条 / 压缩包 {} 个失败 / 收字节 {} / 心跳 {} 次",
        s.msgs, s.broken, s.bytes, s.pings
    );
    if !counts.is_empty() {
        println!("消息类型分布：");
        for (k, v) in &counts {
            println!("  {:<38} {}", k, v);
        }
    }
    if let Some(w) = writer.as_mut() {
        w.finish();
        println!(
            "弹幕落盘：弹幕 {} 条 / SC {} 条 / 礼物 {} 条 / 上船 {} 条",
            w.count_dm, w.count_sc, w.count_gift, w.count_guard
        );
    }
    for (i, x) in samples.iter().enumerate() {
        println!("  样例{}: {}", i + 1, x);
    }
    for (i, x) in gift_samples.iter().enumerate() {
        println!("  礼物样例{}: {}", i + 1, x);
    }
}

fn cli_hls(url: &str, secs: f64, out: PathBuf) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let c = bili::client();
    let lim = crate::session::Limits::default();
    println!("直接跑 HLS 引擎：{} 秒 → {}", secs, out.display());
    let stop = Arc::new(AtomicBool::new(false));
    {
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs_f64(secs.max(0.5)));
            s.store(true, Ordering::Relaxed);
        });
    }
    let base = out.clone();
    let mut idx = 0u32;
    let t0 = Instant::now();
    let res = crate::hls::record_hls(
        &c,
        url,
        lim,
        &stop,
        false,
        || String::new(),
        || {
            idx += 1;
            if idx == 1 {
                base.clone()
            } else {
                base.with_extension(format!("part{}.mp4", idx))
            }
        },
        |_seg, total| {
            print!("\r已写 {:.1} MB", total as f64 / 1_048_576.0);
            let _ = std::io::stdout().flush();
        },
        |_s: &crate::session::SegmentInfo| {},
    );
    match res {
        Ok(o) => println!(
            "\n完成 {:.1} MB / {} 段 / {:?} / 墙钟 {:.1}s",
            o.total_bytes as f64 / 1_048_576.0,
            o.segments.len(),
            o.reason,
            t0.elapsed().as_secs_f64()
        ),
        Err(e) => eprintln!("\n失败: {}", e),
    }
}

fn cli_pull(room: i64, secs: f64, out: PathBuf) {
    let c = bili::client();
    println!("房间 {} 取流地址...", room);
    let p = match bili::play_url(&c, room) {
        Ok(Some(p)) => p,
        Ok(None) => {
            println!("没开播，放弃");
            return;
        }
        Err(e) => {
            eprintln!("取流地址失败: {}", e);
            std::process::exit(1);
        }
    };
    println!(
        "qn={} {}/{}  线路 {}  协议 {}",
        p.qn, p.format, p.codec, p.host, p.protocol
    );

    // HLS 输出是 fMP4，默认文件名换成 .mp4，免得播放器按扩展名误判
    let out = if p.protocol == "http_hls" && out.extension().map(|e| e == "flv").unwrap_or(false) {
        out.with_extension("mp4")
    } else {
        out
    };

    let t0 = Instant::now();
    let mut last_report = Instant::now();
    let mut report = |total: u64| {
        if last_report.elapsed().as_secs() >= 1 {
            last_report = Instant::now();
            let mb = total as f64 / 1_048_576.0;
            print!("\r  {:.2} MB  {:.2} MB/s   ", mb, mb / t0.elapsed().as_secs_f64());
            let _ = std::io::stdout().flush();
        }
    };

    let res: Result<(u64, bili::StopReason), String> = if p.protocol == "http_hls" {
        println!("走 HLS 引擎（m3u8 + fMP4 分片拼接，不做转码）");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let s = stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs_f64(secs.max(0.5)));
                s.store(true, std::sync::atomic::Ordering::Relaxed);
            });
        }
        let base = out.clone();
        let mut idx = 0u32;
        crate::hls::record_hls(
            &c,
            &p.url,
            crate::session::Limits::default(),
            &stop,
            false,
            || String::new(),
            || {
                idx += 1;
                if idx == 1 {
                    base.clone()
                } else {
                    base.with_extension(format!("part{}.mp4", idx))
                }
            },
            |_seg, total| report(total),
            |_s: &crate::session::SegmentInfo| {},
        )
        .map(|o| (o.total_bytes, o.reason))
    } else {
        let never = std::sync::atomic::AtomicBool::new(false);
        bili::download_to_file(&c, &p.url, &out, Some(secs), &never, |total| report(total))
            .map(|(total, reason)| (total, reason))
    };
    println!();
    match res {
        Ok((total, _reason)) => {
            let el = t0.elapsed().as_secs_f64();
            println!(
                "写入 {} MB，用时 {:.1}s，平均 {:.2} MB/s",
                total as f64 / 1_048_576.0,
                el,
                (total as f64 / 1_048_576.0) / el.max(0.001)
            );
            println!("文件 {}", out.display());
        }
        Err(e) => {
            eprintln!("拉流失败: {}", e);
            std::process::exit(1);
        }
    }
}
