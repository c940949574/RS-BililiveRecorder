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
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use cli::{cli_analyze, cli_autofix, cli_bili, cli_danmaku, cli_hls, cli_pull, pad, truncate};
use httpc::probe;

mod amf;
mod autofix;
mod bili;
mod cli;
mod config_api;
mod danmaku;
mod dmlog;
mod dmprobe;
mod flv;
mod hls;
mod httpc;
mod md5;
mod postproc;
mod recorder;
mod session;
mod sha1;
mod tpl;
mod wbi;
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

// config.json 里每个房间长这样：
// {"RoomId":{"HasValue":true,"Value":4493658},"AutoRecord":{...},"CuttingNumber":{...}}
// 除 RoomId / AutoRecord 之外都算房间级覆盖，由 load_rooms 直接遍历原始 JSON 收集，
// 不再用固定结构体——固定结构会静默丢掉没写进结构体的字段。

pub(crate) struct RoomState {
    pub room_id: i64,
    /// B 站真正在用的房间号。老房间号会被重定向（例如 6 → 7734200），
    /// 批量查开播状态只认真实号，否则永远查不到这个房间。
    pub real_id: i64,
    pub auto_record: bool,
    /// 「这一场」要不要录：手动点停止只把这一场关掉，`auto_record` 不动。
    /// 下播后自动按 `auto_record` 复位，对应 C# 的 AutoRecordForThisSession。
    pub auto_session: bool,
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
    /// 手动切片请求（GUI 的「切片」按钮）。录制线程用自己的副本等关键帧，
    /// 置位后由引擎在一次切片里清零，不需要回收。
    pub split_req: Arc<std::sync::atomic::AtomicBool>,
    /// 这一轮取流用的 CDN 域名（`/api/room/{id}/ioStats` 的 streamHost）
    pub stream_host: String,
}

impl RoomState {
    pub(crate) fn new(room_id: i64, auto_record: bool) -> Self {
        Self {
            room_id,
            real_id: room_id,
            auto_record,
            auto_session: auto_record,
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
            split_req: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stream_host: String::new(),
        }
    }

    /// 房间级配置的 API 形态：裸 `autoRecord` + 13 个 optional 字段
    fn config_json(&self) -> serde_json::Value {
        let mut out = serde_json::Map::new();
        out.insert(
            "autoRecord".to_string(),
            serde_json::json!(self.auto_record),
        );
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
    /// 「现在立刻查一次房间状态」：点开始/停止录制时置位，
    /// 轮询线程看到就把这一轮 180 秒的等待打断，马上查一次并开录。
    pub wake_poll: std::sync::Arc<std::sync::atomic::AtomicBool>,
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

    /// 某个房间的配置表（没有这个房间就给 None，等于纯全局）。
    fn room_cfg(&self, room_id: i64) -> Option<&serde_json::Map<String, serde_json::Value>> {
        self.rooms
            .iter()
            .find(|r| r.room_id == room_id)
            .map(|r| &r.cfg)
    }

    /// 房间级覆盖 → 全局覆盖 → 默认表。key 用 camelCase（和 `/api/config/default` 一致）。
    pub(crate) fn eff_bool(&self, room_id: i64, key: &str) -> bool {
        self.cfg
            .with_room(self.room_cfg(room_id), key, |v| v.as_bool(), false)
    }

    pub(crate) fn eff_i64(&self, room_id: i64, key: &str) -> i64 {
        self.cfg
            .with_room(self.room_cfg(room_id), key, |v| v.as_i64(), 0)
    }

    /// 只认显式覆盖（房间 → 全局），不回落默认表。
    /// 给「默认值不能无脑用」的字段：文件名模板、画质偏好、标题过滤。
    pub(crate) fn eff_overridden(&self, room_id: i64, key: &str) -> Option<serde_json::Value> {
        self.cfg.overridden_for(self.room_cfg(room_id), key)
    }

    /// 分段阈值（房间级可覆盖时长/大小）
    pub(crate) fn eff_limits(&self, room_id: i64) -> crate::session::Limits {
        self.cfg.cutting_limits_for(self.room_cfg(room_id))
    }

    fn rooms_json(&self) -> Vec<Room> {
        self.rooms
            .iter()
            .map(|r| {
                let session = r
                    .rec_started
                    .map(|t| t.elapsed().as_secs_f64())
                    .unwrap_or(0.0);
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
                    area_name_child: if r.area.is_empty() {
                        None
                    } else {
                        Some(r.area.clone())
                    },
                    recording: r.recording,
                    streaming: r.live_status == 1,
                    danmaku_connected: r.dm_connected,
                    auto_record_for_this_session: r.auto_session,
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
        let url = args
            .get(1)
            .cloned()
            .unwrap_or_else(|| "http://localhost:7670".to_string());
        match probe(&url) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("探针失败: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }

    // 弹幕链路探针：独立进程按 C# 流程连一次，只统计不落盘，不碰录制
    //   rs-rec-core.exe dmprobe 545068 75
    if args.first().map(|s| s.as_str()) == Some("dmprobe") {
        std::process::exit(dmprobe::run(&args[1..]));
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

    // 离线修复：rs-rec-core.exe autofix <input.flv> [output.flv]
    if args.first().map(|s| s.as_str()) == Some("autofix") {
        let Some(input) = args.get(1).map(PathBuf::from) else {
            eprintln!("用法: rs-rec-core autofix <input.flv> [output.flv]");
            std::process::exit(2);
        };
        cli_autofix(input, args.get(2).map(PathBuf::from));
        return;
    }

    // 只分析不修复：rs-rec-core.exe analyze <input.flv> [--json | --json-indented]
    if args.first().map(|s| s.as_str()) == Some("analyze") {
        let Some(input) = args.get(1).map(PathBuf::from) else {
            eprintln!("用法: rs-rec-core analyze <input.flv> [--json | --json-indented]");
            std::process::exit(2);
        };
        let json = args.iter().any(|a| a == "--json");
        let indent = args.iter().any(|a| a == "--json-indented");
        cli_analyze(input, json, indent);
        return;
    }

    // 拉一段真实流存盘：rs-rec-core.exe pull 1743783069 6 [输出路径]
    if args.first().map(|s| s.as_str()) == Some("pull") {
        let Some(room) = args.get(1).and_then(|s| s.parse::<i64>().ok()) else {
            eprintln!("用法: rs-rec-core pull <roomId> [秒数] [输出路径]");
            std::process::exit(2);
        };
        let secs = args
            .get(2)
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(6.0);
        let out = args.get(3).cloned().unwrap_or_else(|| {
            std::env::temp_dir()
                .join(format!("rs_pull_{}.flv", room))
                .to_string_lossy()
                .to_string()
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
        let secs = args
            .get(2)
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(20.0);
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
        let secs = args
            .get(2)
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(15.0);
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
        wake_poll: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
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
            // liveApiHost 允许自建反代；拼 URL 的地方读进程级变量，这里刷一次
            crate::bili::set_api_host(&store.str_opt("liveApiHost"));
            // 地址族限制同样要落到 HTTP 层，否则只拦弹幕、拉流照样能走另一个栈
            crate::bili::set_outbound_family(crate::ws::Family::from_cfg(&family_name(&store)));
            // 绑定地址带 %zone 时没法传给 socket，这里明说，别让它像以前那样静默失效
            if let Some(w) = crate::bili::NetCfg::from_store(&store).bind_warning() {
                app.log("Warn", w);
            }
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
            app.log(
                "Error",
                format!("读配置失败 {}: {}", config_path.display(), e),
            );
        }
    }
    app.log(
        "Info",
        format!(
            "rs-rec-core {} 已监听 127.0.0.1:{}，工作目录 {}",
            env!("CARGO_PKG_VERSION"),
            port,
            workdir.display()
        ),
    );

    let state = Arc::new(Mutex::new(app));

    // Webhook：URL 取自 global 配置。发送线程要能写日志，所以等 state 建好再构造。
    {
        let (v1, v2) = {
            let a = state.lock().unwrap();
            (a.cfg.str_opt("webHookUrls"), a.cfg.str_opt("webHookUrlsV2"))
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

/// `networkTransportAllowedAddressFamily` 在磁盘和接口里都是**整数**枚举：
/// -1 系统决定 / 0 任意 / 1 仅 IPv4 / 2 IPv6（见 configV3.schema.json）。
///
/// 早先这里用 `str_opt` 读，数字一律拿不到、退化成空串，于是不管用户设什么
/// 都变成 Any——配置看着在、实际从未生效。现在数字和名字都认。
fn family_name(store: &crate::config_api::ConfigStore) -> String {
    let Some(v) = store.overridden("optionalNetworkTransportAllowedAddressFamily") else {
        return "Any".to_string();
    };
    if let Some(n) = v.as_i64() {
        return match n {
            1 => "Ipv4".to_string(),
            2 => "Ipv6".to_string(),
            _ => "Any".to_string(),
        };
    }
    match v.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("ipv4") => "Ipv4".to_string(),
        Some("ipv6") => "Ipv6".to_string(),
        _ => "Any".to_string(),
    }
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
        filter_src: store.str_opt("recordDanmakuFilter"),
        cookie: store.str_opt("cookie"),
        // C# Room.cs 是 Task.Delay(TimingDanmakuRetry)，单位就是毫秒，不用换算
        retry_ms: store.i64_opt("timingDanmakuRetry").clamp(200, 600_000) as u64,
        auth_with_streamer_uid: store.bool_opt("danmakuAuthenticateWithStreamerUid"),
        family: family_name(store),
        logger: None,
        on_live: None,
        // 0=Random 1=Tcp 2=Ws 3=Wss，和 C# 的枚举一致，默认 3
        transport: store.i64_opt("danmakuTransport"),
    }
}

pub(crate) fn describe_limits(l: &crate::session::Limits) -> String {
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

    // 分段策略统一由 ConfigStore 算：CuttingMode 0=禁用 1=按时间(分钟) 2=按大小(MiB)
    let store = crate::config_api::ConfigStore::from_root(&root);

    // 房间条目：RoomId / AutoRecord 是核心字段，其余 `{"HasValue","Value"}` 全是
    // 房间级覆盖（对应 C# 的 RoomConfig 继承 GlobalConfig），必须原样收进 room.cfg，
    // 否则重启之后「给这个房间单独设的画质/分段/弹幕」全丢回全局值。
    let mut out = Vec::new();
    if let Some(arr) = root.get("rooms").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(rid) = obj.get("RoomId") else {
                continue;
            };
            if !rid
                .get("HasValue")
                .and_then(|b| b.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            let Some(id) = rid.get("Value").and_then(|v| v.as_i64()) else {
                continue;
            };
            let auto_record = obj
                .get("AutoRecord")
                .map(|n| {
                    n.get("HasValue").and_then(|b| b.as_bool()).unwrap_or(false)
                        && n.get("Value").and_then(|v| v.as_bool()).unwrap_or(false)
                })
                .unwrap_or(false);

            let mut room = RoomState::new(id, auto_record);
            for (k, v) in obj {
                if k == "RoomId" || k == "AutoRecord" {
                    continue;
                }
                if !v.is_object() {
                    continue;
                }
                let has_value = v.get("HasValue").and_then(|b| b.as_bool()).unwrap_or(false);
                let value = v.get("Value").cloned().unwrap_or(serde_json::Value::Null);
                room.cfg.insert(
                    crate::config_api::file_key_to_api(k),
                    serde_json::json!({ "hasValue": has_value, "value": value }),
                );
            }
            out.push(room);
        }
    }
    Ok((out, store))
}

fn now_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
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

/// 当前 Unix 毫秒
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Unix 毫秒 → `2026-12-07T17:20:00+08:00`
///
/// C# 的 `DateTimeOffset` 默认就序列化成这个形状，GUI 直接 `new Date(...)` 用。
/// 这里直接用 `tpl::civil_from_days`：`stamp_from_unix` 是文件名用的两位年份格式
/// （`261207-173321`），拿它拼 ISO 会得到 `2612-07` 这种废值。
fn iso_local(ms: u64) -> String {
    let local = ms / 1000 + 8 * 3600;
    let days = (local / 86400) as i64;
    let rem = local % 86400;
    let (y, m, d) = crate::tpl::civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+08:00",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 枚举本机处于 Up 状态的网卡（`/api/misc/networkInterfaces`）。
///
/// 标准库没有这个能力，引第三方 crate 又要动离线依赖；这里直接问一次 PowerShell，
/// 形状按 C# 的 `NetworkInterfaceDto` 拼。只有 GUI 打开设置页才调，不在录制热路径上，
/// 一次进程启动的几百毫秒可以接受。失败就返回空数组——与 C# 的 catch 一致。
fn list_network_interfaces() -> serde_json::Value {
    let script = r#"
$ErrorActionPreference = 'SilentlyContinue'
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch {}
$ips = @(Get-NetIPAddress | Where-Object { $_.AddressFamily -in 'IPv4','IPv6' })
$out = @(Get-NetAdapter | Where-Object { $_.Status -eq 'Up' } | ForEach-Object {
  $idx = $_.ifIndex
  $type = switch ($_.InterfaceType) { 6 {'Ethernet'} 71 {'Wireless80211'} 24 {'Loopback'} 131 {'Tunnel'} default {'Unknown'} }
  [pscustomobject]@{
    name = $_.Name
    description = $_.InterfaceDescription
    networkInterfaceType = $type
    addresses = @($ips | Where-Object { $_.InterfaceIndex -eq $idx } | ForEach-Object { $_.IPAddress })
  }
})
ConvertTo-Json -InputObject $out -Depth 4 -Compress
"#;
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output();
    let Ok(o) = out else {
        return serde_json::json!([]);
    };
    let text = String::from_utf8_lossy(&o.stdout);
    let text = text.trim();
    if text.is_empty() {
        return serde_json::json!([]);
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Array(a)) => serde_json::Value::Array(a),
        // 只有一块网卡时 ConvertTo-Json 给的是对象，统一成数组
        Ok(v @ serde_json::Value::Object(_)) => serde_json::json!([v]),
        _ => serde_json::json!([]),
    }
}

fn route(method: &str, path: &str, body: &[u8], state: &Arc<Mutex<App>>) -> (u16, String) {
    let segs: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    match (method, segs.as_slice()) {
        // 字段名对齐 C# 核心（Nerdbank.GitVersioning 的那套）。
        // GUI 只判 HTTP 200，但探针和脚本会挑 fullSemVer / informationalVersion 读。
        ("GET", ["api", "version"]) => {
            let v = env!("CARGO_PKG_VERSION");
            let mut parts = v.split('.');
            let major = parts.next().unwrap_or("0");
            let minor = parts.next().unwrap_or("0");
            let patch = parts.next().unwrap_or("0");
            (
                200,
                json(&serde_json::json!({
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
                })),
            )
        }

        // 专给探针/验收用：一眼看出这个核心到底在干什么，且只读
        ("GET", ["api", "selftest"]) => {
            let app = state.lock().unwrap();
            let uptime = START.get().map(|s| s.elapsed().as_secs()).unwrap_or(0);
            (
                200,
                json(&serde_json::json!({
                    "kind": "rs-rec-core-skeleton",
                    "version": env!("CARGO_PKG_VERSION"),
                    "workdir": app.workdir.to_string_lossy(),
                    "roomCount": app.rooms.len(),
                    "recordingCount": app.rooms.iter().filter(|r| r.recording).count(),
                    "downloadsAnyStream": true,
                    "uptimeSecs": uptime,
                    "note": "真录制核心：会下载正在录的流，别再把它当骨架"
                })),
            )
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
                    let list = app
                        .rooms
                        .iter()
                        .map(|r| (r.room_id, r.auto_record, r.cfg.clone()))
                        .collect::<Vec<_>>();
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
            app.rooms
                .retain(|r| r.room_id != id && r.room_id.to_string() != *key);
            app.log("Info", format!("删除房间 {}", key));
            let path = app.config_path.clone();
            let list = app
                .rooms
                .iter()
                .map(|r| (r.room_id, r.auto_record, r.cfg.clone()))
                .collect::<Vec<_>>();
            if let Err(e) = crate::config_api::save_rooms(&path, &list) {
                app.log("Warn", format!("房间列表写回失败：{}", e));
            }
            (200, json(&serde_json::json!({})))
        }

        // 录制 IO 统计：GUI 靠它画速度条，也是判断「到底有没有在写盘」的唯一可靠指标
        ("GET", ["api", "room", key, "ioStats"]) => {
            let app = state.lock().unwrap();
            match app.rooms.iter().find(|r| r.room_id.to_string() == *key) {
                Some(r) => {
                    let end = now_ms();
                    // 起点用本轮录制开始时间；没在录就给零长度区间，
                    // 免得 GUI 拿到 1970 的时间去画图
                    let start = match r.rec_started {
                        Some(t) => end.saturating_sub(t.elapsed().as_millis() as u64),
                        None => end,
                    };
                    let dur = (end - start) as f64;
                    let secs = (dur / 1000.0).max(0.001);
                    let stats = IoStats {
                        stream_host: if r.stream_host.is_empty() {
                            None
                        } else {
                            Some(r.stream_host.clone())
                        },
                        start_time: Some(iso_local(start)),
                        end_time: Some(iso_local(end)),
                        duration: dur,
                        network_bytes_downloaded: r.total_bytes as i64,
                        // 注意：last_mbps 是最近 0.8 秒的瞬时速度，duration 是整轮时长，
                        // 两者不是同一个窗口——C# 那边是 10 秒滑窗，这里先给瞬时值
                        network_mbps: r.last_mbps,
                        disk_write_duration: 0.0,
                        disk_bytes_written: r.file_size as i64,
                        disk_mbps: r.file_size as f64 / secs / 1_048_576.0,
                    };
                    (200, json(&stats))
                }
                None => (
                    404,
                    json(&serde_json::json!({ "error": "room not found", "key": key })),
                ),
            }
        }

        // 房间级配置必须排在通配的 {action} 前面，否则 POST .../config 会被当成动作吃掉
        ("GET", ["api", "room", key, "config"]) => {
            let app = state.lock().unwrap();
            match app.rooms.iter().find(|r| r.room_id.to_string() == *key) {
                Some(r) => (200, json(&r.config_json())),
                None => (
                    404,
                    json(&serde_json::json!({ "error": "room not found", "key": key })),
                ),
            }
        }
        ("POST", ["api", "room", key, "config"]) => {
            let patch: serde_json::Value =
                serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
            let mut app = state.lock().unwrap();
            let mut resp = serde_json::json!({});
            let mut found = false;
            let mut unknown: Vec<String> = Vec::new();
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
                        // 长期开关跟着改「这一场」：关掉就别再录，打开就允许马上开录
                        room.auto_session = b;
                    }
                    for (k, v) in obj {
                        if k.starts_with("optional") {
                            // 只收默认表里真有的键。否则 GUI 传个拼错的键名会被原样写进
                            // config.json，C# 读不懂、Rust 也不会用，纯垃圾数据。
                            let base = crate::config_api::strip_optional_camel(k);
                            let known = crate::config_api::defaults().get(&base).is_some();
                            if !known {
                                unknown.push(k.clone());
                                continue;
                            }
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
            for k in &unknown {
                app.log("Warn", format!("房间 {} 收到未知配置键 {}，已忽略", key, k));
            }
            app.log("Info", format!("房间 {} 配置已更新", key));
            if found {
                // autoRecord 变了要落盘，否则重启后开关状态回退
                let path = app.config_path.clone();
                let list = app
                    .rooms
                    .iter()
                    .map(|r| (r.room_id, r.auto_record, r.cfg.clone()))
                    .collect::<Vec<_>>();
                if let Err(e) = crate::config_api::save_rooms(&path, &list) {
                    app.log("Warn", format!("房间列表写回失败：{}", e));
                }
                (200, json(&resp))
            } else {
                (
                    404,
                    json(&serde_json::json!({ "error": "room not found", "key": key })),
                )
            }
        }

        ("POST", ["api", "room", key, action]) => {
            let mut app = state.lock().unwrap();
            let mut known = false;
            // 手动点了「开始」：这一轮 180 秒的等待要立刻打断，不能让他干等
            let mut manual_start = false;
            // refresh 要发 HTTP，不能攥着 App 锁做，先记下房间号
            let mut refresh_id: Option<(i64, i64)> = None;
            if let Some(room) = app.rooms.iter_mut().find(|r| r.room_id.to_string() == *key) {
                known = true;
                match *action {
                    "start" => {
                        // 手动开始：长期开关和「这一场」一起打开
                        room.auto_record = true;
                        room.auto_session = true;
                        manual_start = true;
                    }
                    "stop" => {
                        // 对齐 C#：停止只停这一场，autoRecord 不动。
                        // 下播后轮询会按 autoRecord 把「这一场」复位，下一场照常自动录。
                        room.auto_session = false;
                        // 立刻掐流
                        if let Some(s) = room.stop.take() {
                            s.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        room.recording = false;
                    }
                    // 切片：只置位，真正换文件由录制线程在下一个关键帧做。
                    // 以前这里落到 `_ => {}`，GUI 点「切片」拿到 200 却什么都没发生
                    "split" => {
                        room.split_req
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        app.log(
                            "Info",
                            format!("房间 {} 收到切片请求，下一个关键帧换文件", key),
                        );
                    }
                    "refresh" => refresh_id = Some((room.room_id, room.real_id)),
                    _ => {}
                }
            }
            if !known {
                app.log("Warn", format!("对不存在的房间 {} 执行了 {}", key, action));
            }
            if manual_start {
                // 叫醒轮询线程：正常情况下它会立刻查一次开播状态，
                // 在播就直接开录，没播就落到「等待开播」，而不是傻等下一个 180 秒
                app.wake_poll
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                app.log(
                    "Info",
                    format!("房间 {} 手动开始录制，立即检查开播状态", key),
                );
            }
            // refresh：起后台线程拉一次房间信息，别把 HTTP 请求压在路由线程上
            if let Some((rid, real_id)) = refresh_id {
                let core = state.clone();
                std::thread::spawn(move || {
                    let c = crate::bili::client();
                    let res = crate::bili::room_base_info(&c, &[real_id]);
                    let mut app = core.lock().unwrap();
                    match res {
                        Ok(list) => match list.into_iter().next() {
                            Some(b) => {
                                if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == rid) {
                                    r.uid = b.uid;
                                    r.anchor_name = Some(b.uname.clone());
                                    r.live_title = Some(b.title.clone());
                                    r.area = b.area_name.clone();
                                    r.live_status = b.live_status;
                                    r.cover = b.cover.clone();
                                    if b.live_status == 1 {
                                        r.real_id = b.room_id;
                                    }
                                }
                                app.log(
                                    "Info",
                                    format!(
                                        "房间 {} 已刷新：{} · {}（{}）",
                                        rid,
                                        b.uname,
                                        b.title,
                                        if b.live_status == 1 {
                                            "在播"
                                        } else {
                                            "未开播"
                                        }
                                    ),
                                );
                            }
                            None => app
                                .log("Warn", format!("房间 {} 刷新失败：接口没返回这个房间", rid)),
                        },
                        Err(e) => app.log("Warn", format!("房间 {} 刷新失败：{}", rid, e)),
                    }
                });
            }
            // 启停会改 auto_record，跟着落盘
            let path = app.config_path.clone();
            let list = app
                .rooms
                .iter()
                .map(|r| (r.room_id, r.auto_record, r.cfg.clone()))
                .collect::<Vec<_>>();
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

        // 不持锁：这里要起一个 PowerShell 进程，别让几百毫秒的等待卡住录制线程
        ("GET", ["api", "misc", "networkInterfaces"]) => (200, json(&list_network_interfaces())),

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
            // 反代地址同理：改完下一个请求就用新主机
            crate::bili::set_api_host(&app.cfg.str_opt("liveApiHost"));
            crate::bili::set_outbound_family(crate::ws::Family::from_cfg(&family_name(&app.cfg)));
            if let Some(w) = crate::bili::NetCfg::from_store(&app.cfg).bind_warning() {
                app.log("Warn", w);
            }
            // 弹幕同理：GUI 里刚勾上的开关、刚填的 cookie，下一轮录制就该用上
            let dm = dm_cfg_from(&app.cfg);
            app.dm_cfg = dm;
            let desc = describe_limits(&app.cutting);
            let dm_desc = if app.dm_cfg.enabled {
                format!(
                    "弹幕开启（SC={} 礼物={} 上舰={} 传输={}，{}）",
                    app.dm_cfg.super_chat,
                    app.dm_cfg.gift,
                    app.dm_cfg.guard,
                    crate::danmaku::Mode::from_cfg_num(app.dm_cfg.transport).as_str(),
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
            let pick = |v: &str, d: &str| {
                if v.trim().is_empty() {
                    d.to_string()
                } else {
                    v.to_string()
                }
            };
            let vars = crate::tpl::Vars::new(
                if req.context.room_id > 0 {
                    req.context.room_id
                } else {
                    4493658
                },
                &pick(&req.context.name, "测试主播"),
                &pick(&req.context.title, "测试直播标题"),
                &pick(&req.context.area_parent, "虚拟主播"),
                &pick(&req.context.area_child, "日常"),
                &ts,
            );
            match crate::tpl::render(&tpl_text, &vars)
                .and_then(|r| crate::tpl::to_segments(&r.text))
            {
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

        _ => (
            404,
            json(&serde_json::json!({ "error": "not found", "path": path })),
        ),
    }
}

fn json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string())
}

// ---------------------------------------------------------------------------
// 探针：问一个正在跑的核心"你现在什么样"，只读，不改变任何东西
// ---------------------------------------------------------------------------

#[cfg(test)]
mod eff_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// 造一个只有两个房间、不启任何后台线程的 App
    fn app_with(global: serde_json::Value, room_patch: serde_json::Value) -> App {
        let mut store = crate::config_api::ConfigStore::new();
        store.patch(&global);
        let mut r1 = RoomState::new(111, true);
        if let Some(o) = room_patch.as_object() {
            for (k, v) in o {
                r1.cfg.insert(k.clone(), v.clone());
            }
        }
        App {
            workdir: PathBuf::new(),
            rooms: vec![r1, RoomState::new(222, true)],
            cutting: crate::session::Limits::default(),
            dm_cfg: crate::dmlog::DmCfg::default(),
            webhook: crate::webhook::Webhook::new("", "", Arc::new(|_| {})),
            postproc: crate::postproc::PostProc::new("", Arc::new(|_| {})),
            cfg: store,
            config_path: PathBuf::new(),
            wake_poll: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            logs: std::collections::VecDeque::new(),
        }
    }

    /// 房间 111 设 5 分钟、房间 222 不设：两个房间的阈值必须不同
    #[test]
    fn app_limits_follow_room() {
        let app = app_with(
            serde_json::json!({
                "optionalCuttingMode": { "hasValue": true, "value": 1 },
                "optionalCuttingNumber": { "hasValue": true, "value": 100 }
            }),
            serde_json::json!({ "optionalCuttingNumber": { "hasValue": true, "value": 5 } }),
        );
        assert_eq!(
            app.eff_limits(111).max_secs,
            Some(300.0),
            "房间 111 按 5 分钟"
        );
        assert_eq!(
            app.eff_limits(222).max_secs,
            Some(6000.0),
            "房间 222 继承全局 100 分钟"
        );
        assert_eq!(
            app.eff_limits(999).max_secs,
            Some(6000.0),
            "不存在的房间走全局"
        );
    }

    /// bool / 显式覆盖两条路径都要按房间分叉
    #[test]
    fn app_bool_and_override_follow_room() {
        let app = app_with(
            serde_json::json!({
                "optionalSaveStreamCover": { "hasValue": true, "value": false },
                "optionalRecordingQuality": { "hasValue": true, "value": "avc4000" }
            }),
            serde_json::json!({
                "optionalSaveStreamCover": { "hasValue": true, "value": true },
                "optionalRecordingQuality": { "hasValue": true, "value": "hevc8000" }
            }),
        );
        assert!(app.eff_bool(111, "saveStreamCover"), "房间 111 开了封面");
        assert!(
            !app.eff_bool(222, "saveStreamCover"),
            "房间 222 继承全局的关"
        );

        let q = |id: i64| {
            app.eff_overridden(id, "recordingQuality")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
        };
        assert_eq!(q(111), Some("hevc8000".to_string()));
        assert_eq!(q(222), Some("avc4000".to_string()));
    }

    /// 关掉单房间的弹幕：全局开、房间关
    #[test]
    fn app_danmaku_can_be_disabled_per_room() {
        let app = app_with(
            serde_json::json!({ "optionalRecordDanmaku": { "hasValue": true, "value": true } }),
            serde_json::json!({ "optionalRecordDanmaku": { "hasValue": true, "value": false } }),
        );
        assert_eq!(
            app.eff_bool(111, "recordDanmaku"),
            false,
            "房间 111 显式关了弹幕，不能被全局的 true 盖回来"
        );
        assert!(app.eff_bool(222, "recordDanmaku"), "房间 222 继承全局开着");
    }

    /// 房间级配置必须能落盘再读回来。
    ///
    /// 这一条专门防「设了房间级画质/分段，重启之后悄悄变回全局值」：
    /// 之前 save_rooms 只写 RoomId/AutoRecord，生产配置里四个房间确实只剩这两个键。
    #[test]
    fn room_config_survives_save_and_reload() {
        let dir = std::env::temp_dir().join(format!("rs_roompersist_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"version":"3","global":{"optionalCuttingNumber":{"hasValue":false,"value":0}},"rooms":[]}"#,
        )
        .unwrap();

        let mut cfg = serde_json::Map::new();
        cfg.insert(
            "optionalCuttingNumber".into(),
            serde_json::json!({ "hasValue": true, "value": 5 }),
        );
        cfg.insert(
            "optionalRecordMode".into(),
            serde_json::json!({ "hasValue": true, "value": 1 }),
        );
        cfg.insert(
            "optionalRecordingQuality".into(),
            serde_json::json!({ "hasValue": true, "value": "hevc8000" }),
        );
        cfg.insert(
            "optionalFileNameRecordTemplate".into(),
            serde_json::json!({ "hasValue": false, "value": "{{roomId}}" }),
        );
        let rooms = vec![(4493658i64, true, cfg)];
        crate::config_api::save_rooms(&path, &rooms).unwrap();

        // 落盘形态必须是 C# 的平铺 PascalCase，不能漏出 Api 的 optionalXxx 前缀
        let text = std::fs::read_to_string(&path).unwrap();
        let disk: serde_json::Value = serde_json::from_str(&text).unwrap();
        let room_txt = serde_json::to_string(&disk["rooms"]).unwrap();
        assert!(
            room_txt.contains("\"CuttingNumber\""),
            "应写 PascalCase 键: {room_txt}"
        );
        assert!(
            room_txt.contains("\"RoomId\""),
            "RoomId 必须保留: {room_txt}"
        );
        assert!(
            !room_txt.contains("optional"),
            "不该出现 API 键名: {room_txt}"
        );
        assert!(
            disk["global"]["optionalCuttingNumber"].is_object(),
            "写 rooms 不应改动 global 段"
        );

        let (loaded, store) = super::load_rooms(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].room_id, 4493658);
        assert!(loaded[0].auto_record);
        let get = |k: &str| {
            loaded[0]
                .cfg
                .get(k)
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        };
        assert_eq!(
            get("optionalCuttingNumber")["value"].as_i64(),
            Some(5),
            "分段值要读回来"
        );
        assert_eq!(
            get("optionalRecordMode")["value"].as_i64(),
            Some(1),
            "recordMode 要读回来"
        );
        assert_eq!(
            get("optionalRecordingQuality")["value"].as_str(),
            Some("hevc8000"),
            "画质要读回来"
        );
        let tpl = get("optionalFileNameRecordTemplate");
        assert_eq!(
            tpl["hasValue"].as_bool(),
            Some(false),
            "HasValue=false 也要保住"
        );
        assert_eq!(
            tpl["value"].as_str(),
            Some("{{roomId}}"),
            "值即使没启用也不能丢"
        );

        // 读回来的房间配置必须真的参与取值，而不是躺在 Map 里
        let mut store2 = store;
        store2.patch(&serde_json::json!({
            "optionalCuttingMode": { "hasValue": true, "value": 1 },
            "optionalCuttingNumber": { "hasValue": true, "value": 100 }
        }));
        let lim = store2.cutting_limits_for(Some(&loaded[0].cfg));
        assert_eq!(
            lim.max_secs,
            Some(300.0),
            "读回来的 5 分钟要生效，不是全局 100 分钟"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 地址族是整数枚举，不是字符串。早先按字符串读，数字全丢、退化成 Any。
    #[test]
    fn family_reads_enum_numbers() {
        let mut s = crate::config_api::ConfigStore::new();
        let set = |s: &mut crate::config_api::ConfigStore, v: serde_json::Value| {
            s.patch(&serde_json::json!({
                "optionalNetworkTransportAllowedAddressFamily": { "hasValue": true, "value": v }
            }));
        };
        set(&mut s, serde_json::json!(2));
        assert_eq!(super::family_name(&s), "Ipv6", "2 = IPv6");
        set(&mut s, serde_json::json!(1));
        assert_eq!(super::family_name(&s), "Ipv4", "1 = IPv4");
        set(&mut s, serde_json::json!(0));
        assert_eq!(super::family_name(&s), "Any", "0 = 任意");
        set(&mut s, serde_json::json!(-1));
        assert_eq!(super::family_name(&s), "Any", "-1 = 系统决定，等同不干预");
        // 手改配置写成名字也认
        set(&mut s, serde_json::json!("Ipv6"));
        assert_eq!(super::family_name(&s), "Ipv6");
        // 没设就是 Any
        assert_eq!(
            super::family_name(&crate::config_api::ConfigStore::new()),
            "Any"
        );
    }
}
