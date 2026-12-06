//! 录制调度：轮询开播状态 → 自动开录 → 断流重连 → 下播停录。
//!
//! 设计取舍：
//! - 一个房间一个线程，线程里是"取地址 → 下载 → 断了就重取地址"的死循环
//! - 监控线程每 5 秒批量查一次所有房间（一个 HTTP 请求），比逐房间查省得多
//! - 状态更新走同一个 App 锁，但只在每 800ms 落一次盘，不会为每个 64KB 抢锁

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::bili;
use crate::App;

/// 轮询间隔
const POLL: Duration = Duration::from_secs(5);
/// 断流后等多久重连
const RECONNECT_DELAY: Duration = Duration::from_secs(3);

pub fn spawn(core: Arc<Mutex<App>>) {
    std::thread::spawn(move || {
        let client = bili::client();
        loop {
            std::thread::sleep(POLL);

            let (ids, unresolved): (Vec<i64>, Vec<i64>) = {
                let app = core.lock().unwrap();
                let ids = app.rooms.iter().map(|r| r.real_id).collect();
                // real_id 还等于配置号，说明没解析过；这一轮要确认 B 站认不认这个号
                let unresolved = app
                    .rooms
                    .iter()
                    .filter(|r| r.real_id == r.room_id)
                    .map(|r| r.room_id)
                    .collect();
                (ids, unresolved)
            };
            if ids.is_empty() {
                continue;
            }

            // 网络请求放在锁外面，别卡住 API
            let infos = bili::room_base_info(&client, &ids);
            let list = infos.unwrap_or_default();

            // 批量结果里没出现的号，单独解析真实号（老房间会被重定向）
            let got: std::collections::HashSet<i64> = list.iter().map(|i| i.room_id).collect();
            let mut resolved: Vec<(i64, i64)> = Vec::new();
            for pid in unresolved {
                if got.contains(&pid) {
                    continue;
                }
                match bili::resolve_room_id(&client, pid) {
                    Ok(real) if real != pid => resolved.push((pid, real)),
                    Ok(_) => {}
                    Err(_) => {}
                }
            }

            let mut app = core.lock().unwrap();
            for (cfg_id, real) in resolved {
                if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == cfg_id) {
                    r.real_id = real;
                    app.log(
                        "Info",
                        format!("房间 {} 被重定向到真实房间 {}，以后按真实号查状态", cfg_id, real),
                    );
                }
            }
            for info in list {
                if let Some(r) = app.rooms.iter_mut().find(|r| r.real_id == info.room_id) {
                    r.anchor_name = Some(info.uname.clone());
                    r.live_title = if info.title.is_empty() { None } else { Some(info.title.clone()) };
                    r.uid = info.uid;
                    r.live_status = info.live_status;
                    r.area = info.area_name.clone();
                }
            }

            let workdir = app.workdir.clone();
            let mut to_start: Vec<i64> = Vec::new();
            let mut stopped: Vec<i64> = Vec::new();
            for r in app.rooms.iter_mut() {
                let should = r.auto_record && r.live_status == 1;
                if should && !r.recording && r.stop.is_none() {
                    to_start.push(r.room_id);
                } else if !should && r.stop.is_some() {
                    if let Some(s) = r.stop.take() {
                        s.store(true, Ordering::Relaxed);
                    }
                    if r.recording {
                        r.recording = false;
                        stopped.push(r.room_id);
                    }
                }
            }
            for id in stopped {
                app.log("Info", format!("房间 {} 停止录制", id));
            }

            for id in to_start {
                let stop = Arc::new(AtomicBool::new(false));
                if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == id) {
                    r.stop = Some(stop.clone());
                }
                let core2 = core.clone();
                let wd = workdir.clone();
                std::thread::spawn(move || record_worker(core2, id, stop, wd));
            }
        }
    });
}

fn record_worker(core: Arc<Mutex<App>>, room_id: i64, stop: Arc<AtomicBool>, workdir: PathBuf) {
    let client = bili::client();
    let mut total_all: u64 = 0;
    // 连续失败轮数，用来算重连退避
    let mut fail_streak: u32 = 0;

    // 弹幕配置在会话开始时定下来（中途改配置不追溯，跟录制质量一致）
    let dm_cfg = {
        let app = core.lock().unwrap();
        app.dm_cfg.clone()
    };
    let mut dm: Option<crate::dmlog::DmSession> = None;

    // 直播开始/结束这两条事件不按轮次算，所以单独取一份房间信息
    let hook_main = Arc::new({
        let app = core.lock().unwrap();
        app.webhook.clone()
    });
    let stream_ev = {
        let app = core.lock().unwrap();
        app.rooms
            .iter()
            .find(|r| r.room_id == room_id)
            .map(|r| crate::webhook::EventBase {
                room_id,
                short_id: r.real_id,
                name: r.anchor_name.clone().unwrap_or_else(|| room_id.to_string()),
                title: r.live_title.clone().unwrap_or_default(),
                area_parent: String::new(),
                area_child: r.area.clone(),
                recording: true,
                streaming: true,
                danmaku_connected: false,
            })
    };

    {
        let mut app = core.lock().unwrap();
        app.log("Info", format!("房间 {} 开播，开始录制", room_id));
    }
    if hook_main.v2_enabled() {
        if let Some(eb) = stream_ev.as_ref() {
            hook_main.send_v2("StreamStarted", serde_json::Value::Object(eb.to_map()));
        }
    }

    while !stop.load(Ordering::Relaxed) {
        // 1) 取地址（老房间号要用真实号）
        let real_id = {
            let app = core.lock().unwrap();
            app.rooms
                .iter()
                .find(|r| r.room_id == room_id)
                .map(|r| r.real_id)
                .unwrap_or(room_id)
        };
        if dm.is_none() && dm_cfg.enabled {
            let s = crate::dmlog::DmSession::start(real_id, dm_cfg.clone());
            {
                let mut app = core.lock().unwrap();
                app.log(
                    "Info",
                    format!("房间 {} 弹幕连接已启动，xml 跟随视频分段", room_id),
                );
            }
            dm = Some(s);
        }

        let play = match bili::play_url(&client, real_id) {
            Ok(Some(p)) => p,
            Ok(None) => {
                std::thread::sleep(RECONNECT_DELAY);
                continue;
            }
            Err(e) => {
                let mut app = core.lock().unwrap();
                app.log("Warn", format!("房间 {} 取流地址失败: {}", room_id, e));
                drop(app);
                std::thread::sleep(RECONNECT_DELAY);
                continue;
            }
        };

        // 2) 取当前主播名/标题，以及分段阈值
        let (anchor, title, area, limits, file_tpl, raw_mode) = {
            let app = core.lock().unwrap();
            let (a, t, ar) = match app.rooms.iter().find(|r| r.room_id == room_id) {
                Some(r) => (
                    r.anchor_name.clone().unwrap_or_else(|| room_id.to_string()),
                    r.live_title.clone().unwrap_or_default(),
                    r.area.clone(),
                ),
                None => (room_id.to_string(), String::new(), String::new()),
            };
            // recordMode: 0 标准、1 原始数据（官方只有这两个值）
            let raw = app.cfg.i64_opt("recordMode") == 1;
            // 模板只认「用户显式设置」的值：默认表里那行是官方的，照它走会把现有目录结构改掉
            let tpl = app
                .cfg
                .overridden("optionalFileNameRecordTemplate")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_default()
                .to_string();
            (a, t, ar, app.cutting, tpl, raw)
        };

        // 3) 录制。分段全部发生在 record_session 内部——连接不断，只换文件
        let mut seg_idx = 0u32;
        let core_open = core.clone();
        let wd = workdir.clone();
        let anchor_c = anchor.clone();
        let title_c = title.clone();
        let area_c = area.clone();
        let tpl_c = file_tpl.clone();
        let dm_sink = dm.as_ref().map(|s| s.sink());
        let core_prog = core.clone();
        let mut last_upd = Instant::now();
        let mut last_total: u64 = 0;

        let is_hls = play.protocol == "http_hls";
        // HLS 产出是 fMP4，扩展名必须是 mp4，否则播放器会按住 flv 去解
        let ext = if is_hls { "mp4" } else { "flv" };

        // Webhook：每轮录制一个 SessionId，FileOpening / FileClosed 都带它
        let hook = Arc::new({
            let app = core.lock().unwrap();
            app.webhook.clone()
        });
        let session_id = crate::webhook::gen_guid();
        let pp = Arc::new({
            let app = core.lock().unwrap();
            app.postproc.clone()
        });
        let hook_open = hook.clone();
        let hook_seg = hook.clone();
        let eb = crate::webhook::EventBase {
            room_id,
            short_id: real_id,
            name: anchor_c.clone(),
            title: title_c.clone(),
            area_parent: String::new(),
            area_child: area_c.clone(),
            recording: true,
            streaming: true,
            danmaku_connected: dm_sink.is_some(),
        };
        if hook.v2_enabled() {
            let mut d = eb.to_map();
            d.insert("SessionId".into(), serde_json::json!(session_id));
            d.insert("Qn".into(), serde_json::json!(0));
            d.insert("QnDescription".into(), serde_json::json!(""));
            hook.send_v2("SessionStarted", serde_json::Value::Object(d));
        }

        let mut next_path_fn = || {
            seg_idx += 1;
            let p = build_path(&wd, &anchor_c, room_id, &title_c, ext, &tpl_c, &area_c);
            let mut app = core_open.lock().unwrap();
            if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == room_id) {
                r.recording = true;
                if seg_idx == 1 {
                    r.rec_started = Some(Instant::now());
                }
                r.current_file = Some(p.clone());
                r.file_size = 0;
            }
            app.log(
                "Info",
                format!("房间 {} 第 {} 段开始写入 {}", room_id, seg_idx, p.display()),
            );
            drop(app);

            // 每一段配一个同名 xml（C# 的行为：分段即换弹幕文件）
            if let Some(sink) = dm_sink.as_ref() {
                let xml = p.with_extension("xml");
                let meta = crate::dmlog::RoomMeta {
                    room_id,
                    short_id: real_id,
                    name: anchor_c.clone(),
                    title: title_c.clone(),
                    area_parent: String::new(),
                    area_child: area_c.clone(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                };
                if let Err(e) = sink.switch_to(&xml, &meta) {
                    let mut app = core_open.lock().unwrap();
                    app.log("Warn", format!("房间 {} 开弹幕文件失败: {}", room_id, e));
                }
            }

            // Webhook V2：新文件已打开
            if hook_open.v2_enabled() {
                let mut d = eb.to_map();
                d.insert("SessionId".into(), serde_json::json!(session_id));
                d.insert("RelativePath".into(), serde_json::json!(rel_of(&wd, &p)));
                d.insert("FileOpenTime".into(), serde_json::json!(crate::dmlog::iso_now()));
                d.insert("Qn".into(), serde_json::json!(0));
                d.insert("QnDescription".into(), serde_json::json!(""));
                hook_open.send_v2("FileOpening", serde_json::Value::Object(d));
            }

            p
        };
        let mut progress_fn = |seg_bytes: u64, session_bytes: u64| {
            if last_upd.elapsed().as_millis() < 800 {
                return;
            }
            let dt = last_upd.elapsed().as_secs_f64();
            let mbps = (session_bytes.saturating_sub(last_total)) as f64
                / dt.max(0.001)
                / 1_048_576.0
                * 8.0;
            last_upd = Instant::now();
            last_total = session_bytes;
            if let Ok(mut app) = core_prog.lock() {
                if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == room_id) {
                    r.file_size = seg_bytes;
                    r.total_bytes = total_all + session_bytes;
                    r.last_mbps = mbps;
                }
            }
        };

        // 一段写完就发 FileClosed / V1：webhook 里最有用的一条，不能等到整轮结束
        let pp_seg = pp.clone();
        let mut seg_hook = |s: &crate::session::SegmentInfo| {
            let want_hook = hook_seg.v1_enabled() || hook_seg.v2_enabled();
            if !want_hook && !pp_seg.enabled() {
                return;
            }
            let rel = rel_of(&wd, &s.path);
            let dur = (s.last_ts - s.first_ts).max(0.0);
            // 后处理：不管 webhook 开没开都要跑
            if pp_seg.enabled() {
                pp_seg.fire(crate::postproc::JobInfo {
                    file: s.path.clone(),
                    room_id,
                    name: anchor_c.clone(),
                    title: title_c.clone(),
                    duration: dur,
                    size: s.bytes,
                    event: "segment",
                });
            }
            let close_secs = crate::dmlog::now_unix();
            let open_secs = close_secs - dur.round() as i64;
            let open_s = crate::dmlog::iso_from_unix(open_secs);
            let close_s = crate::dmlog::iso_from_unix(close_secs);
            if hook_seg.v2_enabled() {
                let mut d = eb.to_map();
                d.insert("SessionId".into(), serde_json::json!(session_id));
                d.insert("RelativePath".into(), serde_json::json!(rel.clone()));
                d.insert("FileSize".into(), serde_json::json!(s.bytes as i64));
                d.insert("Duration".into(), serde_json::json!(dur));
                d.insert("FileOpenTime".into(), serde_json::json!(open_s));
                d.insert("FileCloseTime".into(), serde_json::json!(close_s));
                hook_seg.send_v2("FileClosed", serde_json::Value::Object(d));
            }
            if hook_seg.v1_enabled() {
                hook_seg.send_v1(room_id, &anchor_c, &title_c, &rel, s.bytes, &open_s, &close_s);
            }
        };

        {
            let mut app = core.lock().unwrap();
            app.log(
                "Info",
                format!(
                    "房间 {} 取到 {} / {} / {}，用 {} 引擎",
                    room_id,
                    play.protocol,
                    play.format,
                    play.codec,
                    if is_hls {
                        "HLS"
                    } else if raw_mode {
                        "FLV·原始数据"
                    } else {
                        "FLV"
                    }
                ),
            );
        }

        let res = if is_hls {
            crate::hls::record_hls(
                &client,
                &play.url,
                limits,
                &stop,
                &mut next_path_fn,
                &mut progress_fn,
                &mut seg_hook,
            )
        } else {
            crate::session::record_session(
                &client,
                &play.url,
                limits,
                &stop,
                raw_mode,
                &mut next_path_fn,
                &mut progress_fn,
                &mut seg_hook,
            )
        };

        let out = match res {
            Ok(v) => v,
            Err(e) => {
                fail_streak = fail_streak.saturating_add(1);
                let mut app = core.lock().unwrap();
                if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == room_id) {
                    r.file_size = 0;
                }
                // 失败重连退避：3s → 6s → 12s → 24s（封顶 30s）。
                // 固定 3 秒在网络抖动或风控期间会把取流接口打爆，反而更难恢复。
                let backoff = RECONNECT_DELAY
                    .saturating_mul(1u32 << fail_streak.min(3))
                    .min(Duration::from_secs(30));
                app.log(
                    "Warn",
                    format!(
                        "房间 {} 这一轮录制失败（连续第 {} 次，{} 秒后重试）: {}",
                        room_id,
                        fail_streak,
                        backoff.as_secs(),
                        e
                    ),
                );
                drop(app);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(backoff);
                continue;
            }
        };

        total_all += out.total_bytes;
        // 这一轮至少连上了流，退避清零
        fail_streak = 0;
        {
            let mut app = core.lock().unwrap();
            if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == room_id) {
                r.total_bytes = total_all;
            }
            for s in &out.segments {
                // FLV 的 base_ts 是毫秒；HLS 记的是首片媒体序号（一片约 1 秒），不能混着打
                let origin = if out.engine == "hls" {
                    format!("起始分片 #{}", s.base_ts)
                } else {
                    format!("流内起点 {:.3}s", s.base_ts as f64 / 1000.0)
                };
                app.log(
                    "Info",
                    format!(
                        "房间 {} [{}] 收尾一段 {:.1} MB / {} tag / 段内 {:.1}s→{:.1}s / {} {}",
                        room_id,
                        out.engine,
                        s.bytes as f64 / 1_048_576.0,
                        s.tags,
                        s.first_ts,
                        s.last_ts,
                        origin,
                        s.path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default()
                    ),
                );
            }
            if out.segments.is_empty() {
                app.log(
                    "Warn",
                    format!("房间 {} 这一轮一个 tag 都没读到，准备重连", room_id),
                );
            }
            let tail = match out.reason {
                bili::StopReason::Stopped => "，已按要求停止",
                bili::StopReason::StreamEnd => "，连接断开，准备重连",
                bili::StopReason::SegmentDone => "，分段结束",
            };
            app.log(
                "Info",
                format!(
                    "房间 {} 本轮共 {:.1} MB / {} 段{}",
                    room_id,
                    out.total_bytes as f64 / 1_048_576.0,
                    out.segments.len(),
                    tail
                ),
            );
        }

        // Webhook V2：这一轮录制结束
        if hook.v2_enabled() {
            let mut d = eb.to_map();
            d.insert("SessionId".into(), serde_json::json!(session_id));
            hook.send_v2("SessionEnded", serde_json::Value::Object(d));
        }

        // 后处理 session 事件：一轮通常就一段，取最后一段
        if pp.enabled() {
            if let Some(s) = out.segments.last() {
                pp.fire(crate::postproc::JobInfo {
                    file: s.path.clone(),
                    room_id,
                    name: anchor_c.clone(),
                    title: title_c.clone(),
                    duration: (s.last_ts - s.first_ts).max(0.0),
                    size: s.bytes,
                    event: "session",
                });
            }
        }

        match out.reason {
            bili::StopReason::Stopped => break,
            _ => std::thread::sleep(RECONNECT_DELAY),
        }
    }

    // Webhook V2：直播结束（本线程退出意味着这一轮直播不再录）
    if hook_main.v2_enabled() {
        if let Some(eb) = stream_ev.as_ref() {
            let mut e2 = eb.clone();
            e2.recording = false;
            e2.streaming = false;
            hook_main.send_v2("StreamEnded", serde_json::Value::Object(e2.to_map()));
        }
    }

    if let Some(mut s) = dm.take() {
        let sink = s.sink();
        let (dmn, sc, gift, guard) = sink.totals();
        s.finish();
        let mut app = core.lock().unwrap();
        app.log(
            "Info",
            format!(
                "房间 {} 弹幕收尾，本轮累计 弹幕 {} / SC {} / 礼物 {} / 上舰 {}",
                room_id, dmn, sc, gift, guard
            ),
        );
    }

    // 收尾：清掉 stop 让监控线程以后还能再开，状态归零
    {
        let mut app = core.lock().unwrap();
        if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == room_id) {
            let mine = r.stop.as_ref().map(|s| Arc::ptr_eq(s, &stop)).unwrap_or(false);
            if mine {
                r.stop = None;
            }
            r.recording = false;
            r.rec_started = None;
            r.last_mbps = 0.0;
        }
        app.log("Info", format!("房间 {} 录制线程结束，累计 {}", room_id, total_all));
    }
}

/// 相对工作目录的路径，分隔符统一成 `/`
fn rel_of(base: &Path, p: &Path) -> String {
    p.strip_prefix(base)
        .map(|q| q.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| p.to_string_lossy().to_string())
}

fn build_path(
    workdir: &Path,
    anchor: &str,
    room_id: i64,
    title: &str,
    ext: &str,
    template: &str,
    area: &str,
) -> PathBuf {
    let stamp = local_stamp();

    // 配了模板就按模板走；没配（或模板坏了）仍用老的固定命名，
    // 这样升级不会让现有目录结构突然多一层。
    if !template.trim().is_empty() {
        let vars = crate::tpl::Vars::new(room_id, anchor, title, "", area, &stamp);
        if let Ok(r) = crate::tpl::render(template, &vars) {
            if let Ok(segs) = crate::tpl::to_segments(&r.text) {
                let mut p = workdir.to_path_buf();
                for s in &segs {
                    p.push(s);
                }
                // 扩展名由实际录制格式决定，模板里写什么都不作数
                p.set_extension(ext);
                return dedupe(p, ext);
            }
        }
        // 模板有问题不能把录制也弄停：落回默认命名
    }

    let dir_name = format!("{}-{}", sanitize(anchor, 40), room_id);
    let file_name = format!(
        "{}_{}_{}.{}",
        sanitize(anchor, 40),
        stamp,
        sanitize(title, 50),
        ext
    );
    dedupe(workdir.join(dir_name).join(file_name), ext)
}

/// 断流重连可能落在同一秒，不能把上一段覆盖掉：撞名就往后加 _2 .. _999
fn dedupe(path: PathBuf, ext: &str) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    for i in 2..1000 {
        let cand = path.with_file_name(format!("{}_{}.{}", stem, i, ext));
        if !cand.exists() {
            return cand;
        }
    }
    path
}

fn sanitize(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for c in s.chars().take(max_chars) {
        let bad = matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (c as u32) < 0x20;
        out.push(if bad { '_' } else { c });
    }
    let trimmed = out.trim().trim_end_matches('.').to_string();
    if trimmed.is_empty() {
        "未命名".to_string()
    } else {
        trimmed
    }
}

/// yymmdd-HHmmss，按 UTC+8 算（录制机上只关心本地时间）
fn local_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        + 8 * 3600;
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:02}{:02}{:02}-{:02}{:02}{:02}",
        y % 100,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant 的 civil_from_days
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
