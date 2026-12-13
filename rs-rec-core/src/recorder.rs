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

/// 这一轮该不该录：长期开关 + 「这一场」开关 + 在播 + 标题没被过滤。
///
/// 两个开关分开是为了对齐 C#：手动点停止只关 `auto_session`，`auto_record` 保留，
/// 下一场开播还按它自动录。
fn should_record(r: &crate::RoomState) -> bool {
    r.auto_record && r.auto_session && r.live_status == 1 && !r.title_blocked
}

/// 轮询间隔：`timingCheckInterval`（秒），C# 默认 180。钳在 2 秒~1 小时——
/// 设成 0 会把取流接口打爆，设成一天等于不刷新。
fn poll_interval(cfg: &crate::config_api::ConfigStore) -> Duration {
    let s = cfg.i64_opt("timingCheckInterval");
    Duration::from_secs(if s <= 0 {
        180
    } else {
        (s as u64).clamp(2, 3600)
    })
}

/// 断流后等多久重连：`timingStreamRetry`（毫秒），C# 默认 6000。
fn reconnect_delay(cfg: &crate::config_api::ConfigStore) -> Duration {
    let ms = cfg.i64_opt("timingStreamRetry");
    Duration::from_millis(if ms <= 0 {
        6_000
    } else {
        (ms as u64).clamp(500, 600_000)
    })
}

/// 没有匹配到可用画质时的退避：`timingStreamRetryNoQn`（秒，C# 默认 90）。
/// 注意单位与 `timingStreamRetry` 不同，C# 那边也是 `*1000` 才对。
fn no_qn_delay(cfg: &crate::config_api::ConfigStore) -> Duration {
    let s = cfg.i64_opt("timingStreamRetryNoQn");
    Duration::from_secs(if s <= 0 {
        90
    } else {
        (s as u64).clamp(5, 3600)
    })
}

/// 把 `titleFilterPatterns` 的多行文本编译成正则表：跳过空行，非法正则静默丢弃
/// （一条写错不该让进程崩，也不该把其他规则一起废掉）。
fn compile_title_filters(raw: Option<&str>) -> Vec<regex::Regex> {
    raw.map(|s| {
        s.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .filter_map(|l| regex::Regex::new(l).ok())
            .collect()
    })
    .unwrap_or_default()
}

/// 标题是否被黑名单拦住。空规则集或空标题都放行。
fn title_blocked(filters: &[regex::Regex], title: Option<&str>) -> bool {
    if filters.is_empty() {
        return false;
    }
    match title {
        Some(t) => filters.iter().any(|re| re.is_match(t)),
        None => false,
    }
}

/// 封面 URL 的扩展名（`.jpg` / `.png` / `.webp`），拿不到就按 `.jpg` 处理。
/// 只取最后一个路径段，并且切掉 query/fragment。
fn cover_ext(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or("");
    match name.rsplit_once('.') {
        Some((_, e))
            if !e.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            format!(".{}", e.to_ascii_lowercase())
        }
        _ => ".jpg".to_string(),
    }
}

/// 把直播封面存到视频文件旁边，命名同官方：`录像.flv` → `录像.cover.jpg`。
/// 失败最多重试 3 次（间隔递增），全挂了返回 None 由调用方记日志。
fn save_cover_file(
    client: &reqwest::blocking::Client,
    url: &str,
    video: &std::path::Path,
) -> Option<std::path::PathBuf> {
    if url.trim().is_empty() {
        return None;
    }
    let target = video.with_extension(format!("cover{}", cover_ext(url)));
    for attempt in 1..=3u32 {
        let ok = client
            .get(url)
            .send()
            .ok()
            .filter(|r| r.status().is_success())
            .and_then(|r| r.bytes().ok())
            .filter(|b| !b.is_empty())
            .map(|b| std::fs::write(&target, &b).is_ok())
            .unwrap_or(false);
        if ok {
            return Some(target);
        }
        if attempt < 3 {
            std::thread::sleep(Duration::from_millis(300 * attempt as u64));
        }
    }
    None
}

pub fn spawn(core: Arc<Mutex<App>>) {
    std::thread::spawn(move || {
        // 对齐 C# Room.cs:99-104：启动错峰 ~1.5 秒后立刻刷一次，之后才按
        // TimingCheckInterval 周期跑。否则默认 180 秒意味着开机三分钟房间名还是空的。
        let mut first_round = true;
        // 上一次轮询失败的原因，用来「只报一次、恢复再报一条」
        let mut last_poll_err: Option<String> = None;
        loop {
            // 每轮按当前配置重建：GUI 改了超时/代理/主机，不用重启进程就生效。
            let (poll, client) = {
                let app = core.lock().unwrap();
                (
                    poll_interval(&app.cfg),
                    bili::NetCfg::from_store(&app.cfg).client(),
                )
            };
            // 等下一次轮询。点「开始/停止录制」会把 wake_poll 置位，
            // 这里每 250ms 看一眼：被叫醒就立刻去查，没叫醒就照常等到周期结束。
            // 以前是直接 sleep(180s)，用户点了开始要等三分钟才真正开录，看起来像没反应。
            let wait = if first_round {
                Duration::from_millis(1500)
            } else {
                poll
            };
            let deadline = Instant::now() + wait;
            loop {
                let woken = {
                    let app = core.lock().unwrap();
                    app.wake_poll.swap(false, Ordering::Relaxed)
                };
                if woken {
                    break;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(250)));
            }
            first_round = false;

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
            // 这里以前是 `unwrap_or_default()`：查询失败等于「所有房间都没开播」，
            // 界面上只剩房间名空白、什么都不录，完全看不出原因（设错地址族时就是这样）。
            // 同一条错误只报一次，恢复时再补一条，避免每 180 秒刷一次。
            let mut poll_recovered = false;
            let list = match infos {
                Ok(v) => {
                    if last_poll_err.take().is_some() {
                        poll_recovered = true;
                    }
                    v
                }
                Err(e) => {
                    if last_poll_err.as_deref() != Some(e.as_str()) {
                        let mut app = core.lock().unwrap();
                        app.log(
                            "Warn",
                            format!("房间状态查询失败（{} 个房间）：{}", ids.len(), e),
                        );
                        last_poll_err = Some(e);
                    }
                    Vec::new()
                }
            };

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
            if poll_recovered {
                app.log("Info", "房间状态查询已恢复正常");
            }
            for (cfg_id, real) in resolved {
                if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == cfg_id) {
                    r.real_id = real;
                    app.log(
                        "Info",
                        format!(
                            "房间 {} 被重定向到真实房间 {}，以后按真实号查状态",
                            cfg_id, real
                        ),
                    );
                }
            }
            for info in list {
                if let Some(r) = app.rooms.iter_mut().find(|r| r.real_id == info.room_id) {
                    r.anchor_name = Some(info.uname.clone());
                    r.live_title = if info.title.is_empty() {
                        None
                    } else {
                        Some(info.title.clone())
                    };
                    r.uid = info.uid;
                    r.live_status = info.live_status;
                    r.area = info.area_name.clone();
                    r.cover = info.cover.clone();
                }
            }

            let workdir = app.workdir.clone();
            // 标题黑名单：titleFilterPatterns 按行切成多条正则，任意一条命中就跳过录制。
            // 语义跟官方 DoesTitleAllowRecord 一致——是「命中就不录」，不是白名单。
            // 官方那边要 0.5 秒超时保护（.NET 正则可能回溯爆炸），Rust 的 regex 是
            // 线性时间，不需要这层护栏。
            //
            // 房间可以有自己的黑名单：房间级显式设了就用房间的，否则继承全局。
            // 先把每个房间的有效文本取出来，避免后面 iter_mut 时和 app.cfg 抢借用。
            let global_pattern = app
                .cfg
                .overridden("optionalTitleFilterPatterns")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let per_room: Vec<(i64, Option<String>)> = app
                .rooms
                .iter()
                .map(|r| {
                    let own = r
                        .cfg
                        .get("optionalTitleFilterPatterns")
                        .filter(|n| n.get("hasValue").and_then(|b| b.as_bool()).unwrap_or(false))
                        .and_then(|n| n.get("value"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    (r.room_id, own.or_else(|| global_pattern.clone()))
                })
                .collect();
            // 同一份文本在一轮里只编译一次
            let mut filter_cache: std::collections::HashMap<Option<String>, Vec<regex::Regex>> =
                std::collections::HashMap::new();

            let mut to_start: Vec<i64> = Vec::new();
            let mut stopped: Vec<i64> = Vec::new();
            let mut block_notes: Vec<(i64, bool, String)> = Vec::new();
            for (r, (_, pat)) in app.rooms.iter_mut().zip(per_room.iter()) {
                let filters = filter_cache
                    .entry(pat.clone())
                    .or_insert_with(|| compile_title_filters(pat.as_deref()));
                let blocked = title_blocked(filters, r.live_title.as_deref());
                if blocked != r.title_blocked {
                    r.title_blocked = blocked;
                    block_notes.push((
                        r.room_id,
                        blocked,
                        r.live_title.clone().unwrap_or_default(),
                    ));
                }
                // 下播就把「这一场」复位成长期开关的值：手动停过的那一场结束了，
                // 下一场开播该按 autoRecord 自动录，不能一直停着。
                if r.live_status != 1 {
                    r.auto_session = r.auto_record;
                }
                let should = should_record(r);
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
            for (id, blocked, title) in block_notes {
                app.log(
                    "Info",
                    if blocked {
                        format!("房间 {} 标题命中过滤规则，跳过录制：{}", id, title)
                    } else {
                        format!(
                            "房间 {} 标题已不再命中过滤规则，恢复录制判断：{}",
                            id, title
                        )
                    },
                );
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

/// 这个房间的弹幕配置：房间级 optionalRecordDanmaku* 优先，没设就继承全局
/// （否则某个房间单独关掉弹幕也关不掉）。开播时建会话用一次，之后每次换段再取一次，
/// 这样改过滤规则 / 勾选项不用重启核心，等到下一个分段就生效。
fn dm_cfg_for(core: &Arc<Mutex<App>>, room_id: i64) -> crate::dmlog::DmCfg {
    let app = core.lock().unwrap();
    let mut c = app.dm_cfg.clone();
    if let Some(v) = app
        .eff_overridden(room_id, "recordDanmaku")
        .and_then(|v| v.as_bool())
    {
        c.enabled = v;
    }
    if let Some(v) = app
        .eff_overridden(room_id, "recordDanmakuSuperChat")
        .and_then(|v| v.as_bool())
    {
        c.super_chat = v;
    }
    if let Some(v) = app
        .eff_overridden(room_id, "recordDanmakuGift")
        .and_then(|v| v.as_bool())
    {
        c.gift = v;
    }
    if let Some(v) = app
        .eff_overridden(room_id, "recordDanmakuGuard")
        .and_then(|v| v.as_bool())
    {
        c.guard = v;
    }
    if let Some(v) = app
        .eff_overridden(room_id, "recordDanmakuRaw")
        .and_then(|v| v.as_bool())
    {
        c.raw = v;
    }
    // 过滤规则也能按房间设：某个房间单独屏蔽抽奖弹幕，不影响别的房间
    if let Some(s) = app
        .eff_overridden(room_id, "recordDanmakuFilter")
        .and_then(|v| v.as_str().map(str::to_string))
    {
        c.filter_src = s;
    }
    // 传输方式也可以按房间设：某个房间被网络策略挡了 wss，可以只给它开 tcp
    c.transport = app.eff_i64(room_id, "danmakuTransport");
    c
}

fn record_worker(core: Arc<Mutex<App>>, room_id: i64, stop: Arc<AtomicBool>, workdir: PathBuf) {
    let client = bili::client();
    let mut total_all: u64 = 0;
    // 连续失败轮数，用来算重连退避
    let mut fail_streak: u32 = 0;

    // 开播时定一份：连接方式、鉴权这些整场不变
    let dm_cfg = dm_cfg_for(&core, room_id);
    // 录像开始后会长时间待在内层循环，弹幕侧的连接结果、地址族回落、连不上
    // 都只能由弹幕线程自己往主日志写，等外层轮询取是取不到的
    let mut dm_cfg = dm_cfg;
    {
        let core_dm = core.clone();
        let rid = room_id;
        dm_cfg.logger = Some(crate::dmlog::DmLogger(std::sync::Arc::new(
            move |lvl: &str, msg: &str| {
                let mut app = core_dm.lock().unwrap();
                app.log(lvl, format!("房间 {} 弹幕：{}", rid, msg));
                if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == rid) {
                    // 与 C# 的 DanmakuConnected 同义：连接是否建立。回落也属于连上了
                    r.dm_connected = !msg.starts_with("连接失败");
                }
            },
        )));
    }
    // LIVE / PREPARING / ROOM_CHANGE / ROOM_LOCK / CUT_OFF 这些状态机消息不写进弹幕 xml
    // （C# 的 BasicDanmakuWriter 只认评论/SC/礼物/上舰四种），但它们比 HTTP 轮询早到，
    // 所以接到房间状态上：界面能立刻变「未开播」，标题/分区变更也不用等下一轮。
    {
        let core_live = core.clone();
        let rid = room_id;
        dm_cfg.on_live = Some(crate::dmlog::DmLiveHook(std::sync::Arc::new(
            move |ev: &crate::dmlog::LiveEvent| {
                use crate::dmlog::LiveEvent as E;
                let mut app = core_live.lock().unwrap();
                match ev {
                    E::Start => {
                        if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == rid) {
                            r.live_status = 1;
                        }
                        app.log("Info", format!("房间 {rid} 弹幕推送：开播"));
                    }
                    E::End => {
                        if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == rid) {
                            r.live_status = 0;
                        }
                        app.log("Info", format!("房间 {rid} 弹幕推送：下播"));
                    }
                    E::RoomChange {
                        title,
                        parent_area,
                        area,
                    } => {
                        let mut changed = Vec::new();
                        if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == rid) {
                            if let Some(t) = title {
                                if r.live_title.as_deref() != Some(t.as_str()) {
                                    r.live_title = Some(t.clone());
                                    changed.push(format!("标题「{t}」"));
                                }
                            }
                            if let Some(a) = area {
                                if r.area != *a {
                                    r.area = a.clone();
                                    changed.push(format!("分区「{a}」"));
                                }
                            }
                        }
                        // 内容没变就别刷日志：ROOM_CHANGE 会和轮询同时报同一条信息
                        if !changed.is_empty() {
                            let pa = parent_area
                                .as_ref()
                                .map(|p| format!("，父分区「{p}」"))
                                .unwrap_or_default();
                            app.log(
                                "Info",
                                format!(
                                    "房间 {rid} 弹幕推送：房间信息变更 {}{pa}",
                                    changed.join("、")
                                ),
                            );
                        }
                    }
                    E::RoomLock => {
                        app.log("Warn", format!("房间 {rid} 弹幕推送：直播间被封禁"));
                    }
                    E::CutOff => {
                        app.log("Warn", format!("房间 {rid} 弹幕推送：直播被管理员切断"));
                    }
                }
            },
        )));
    }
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
        // 主播 uid：danmakuAuthenticateWithStreamerUid 打开时鉴权要用它
        let streamer_uid = {
            let app = core.lock().unwrap();
            app.rooms
                .iter()
                .find(|r| r.room_id == room_id)
                .map(|r| r.uid)
                .unwrap_or(0)
        };
        if dm.is_none() && dm_cfg.enabled {
            let s = crate::dmlog::DmSession::start(real_id, dm_cfg.clone(), streamer_uid);
            {
                let mut app = core.lock().unwrap();
                app.log(
                    "Info",
                    format!(
                        "房间 {} 弹幕连接已启动（传输 {}，地址族 {}），xml 跟随视频分段",
                        room_id,
                        crate::danmaku::Mode::from_cfg_num(dm_cfg.transport).as_str(),
                        dm_cfg.family
                    ),
                );
            }
            dm = Some(s);
        }
        // 弹幕连接状态由弹幕线程经 logger 实时维护（连接成功/失败都会写一次），
        // 这里不再用外层轮询覆盖：外层在录制期间根本不回来，覆盖只会把状态写成旧值。

        // 画质偏好只认用户显式设置过的值（房间级优先）：默认串是官方那行 avc10000,hevc10000，
        // 照它回落会改变所有人的选流行为（原生逻辑是“qn 最高就行”）。
        let wanted = {
            let app = core.lock().unwrap();
            app.eff_overridden(room_id, "recordingQuality")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .map(|s| bili::parse_allowed_qn(&s))
                .unwrap_or_default()
        };

        let play = match bili::play_url_with(&client, real_id, &wanted) {
            Ok(Some(p)) => p,
            Ok(None) => {
                // 没匹配到画质属于「等下一档上架」，用比断流更长的退避，
                // 否则会以 6 秒一次的频率空打取流接口。
                let d = {
                    let app = core.lock().unwrap();
                    no_qn_delay(&app.cfg)
                };
                std::thread::sleep(d);
                continue;
            }
            Err(e) => {
                let mut app = core.lock().unwrap();
                app.log("Warn", format!("房间 {} 取流地址失败: {}", room_id, e));
                drop(app);
                let d = {
                    let app = core.lock().unwrap();
                    reconnect_delay(&app.cfg)
                };
                std::thread::sleep(d);
                continue;
            }
        };

        {
            // 选流结果写日志：画质配置不生效时，第一时间能看出选到的是哪档
            let mut app = core.lock().unwrap();
            // 记下这一轮用的 CDN 域名，给 /api/room/{id}/ioStats 的 streamHost。
            // 只存域名：C# 那边 StreamHost 就是纯域名，带 scheme 显示出来很怪
            let host_only = play
                .host
                .rsplit("://")
                .next()
                .unwrap_or(&play.host)
                .to_string();
            if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == room_id) {
                r.stream_host = host_only;
            }
            app.log(
                "Info",
                format!(
                    "房间 {} 选中 {} qn={}（{}）{}",
                    room_id,
                    play.codec,
                    play.qn,
                    play.protocol,
                    if wanted.is_empty() {
                        "".to_string()
                    } else {
                        format!("，已按配置匹配 {} 档偏好", wanted.len())
                    }
                ),
            );
        }

        // 2) 取当前主播名/标题，以及分段阈值
        let (anchor, title, area, limits, file_tpl, raw_mode, cover, save_cover) = {
            let app = core.lock().unwrap();
            let (a, t, ar, cv) = match app.rooms.iter().find(|r| r.room_id == room_id) {
                Some(r) => (
                    r.anchor_name.clone().unwrap_or_else(|| room_id.to_string()),
                    r.live_title.clone().unwrap_or_default(),
                    r.area.clone(),
                    r.cover.clone(),
                ),
                None => (
                    room_id.to_string(),
                    String::new(),
                    String::new(),
                    String::new(),
                ),
            };
            // recordMode: 0 标准、1 原始数据（官方只有这两个值）
            let raw = app.eff_i64(room_id, "recordMode") == 1;
            // 模板只认「用户显式设置」的值：默认表里那行是官方的，照它走会把现有目录结构改掉
            let tpl = app
                .eff_overridden(room_id, "fileNameRecordTemplate")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_default();
            (
                a,
                t,
                ar,
                app.eff_limits(room_id),
                tpl,
                raw,
                cv,
                app.eff_bool(room_id, "saveStreamCover"),
            )
        };

        // 房间级配置到底生效了没有，开录那一刻写一条：出问题时第一眼看这里
        {
            let mut app = core.lock().unwrap();
            let qn = app
                .eff_overridden(room_id, "recordingQuality")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "未指定（qn 最高）".to_string());
            let msg = format!(
                "房间 {} 生效配置：分段 {}｜画质 {}｜recordMode {}｜封面 {}",
                room_id,
                crate::describe_limits(&limits),
                qn,
                if raw_mode { "原始数据" } else { "标准" },
                if save_cover { "开" } else { "关" }
            );
            app.log("Info", msg);
        }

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

            // 封面：每开一段存一张（时机同官方 RecordFileOpening）。
            // 丢线程里下，别让一张图拖慢开录。
            if save_cover && !cover.is_empty() {
                let cl = crate::bili::client();
                let url = cover.clone();
                let video = p.clone();
                let core_cv = core_open.clone();
                std::thread::spawn(move || match save_cover_file(&cl, &url, &video) {
                    Some(t) => {
                        let mut app = core_cv.lock().unwrap();
                        app.log(
                            "Info",
                            format!("房间 {} 封面已保存: {}", room_id, t.display()),
                        );
                    }
                    None => {
                        let mut app = core_cv.lock().unwrap();
                        app.log("Warn", format!("房间 {} 封面下载失败: {}", room_id, url));
                    }
                });
            }

            // 每一段配一个同名 xml（C# 的行为：分段即换弹幕文件）
            if let Some(sink) = dm_sink.as_ref() {
                // 换段是唯一能无痛换配置的时机：弹幕线程不用停，旧文件照常收尾。
                // 改过滤规则 / 勾选项从此不用重启核心，等下一段就生效。
                sink.reload(&dm_cfg_for(&core_open, room_id));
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
                d.insert(
                    "FileOpenTime".into(),
                    serde_json::json!(crate::dmlog::iso_now()),
                );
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
            if session_bytes < last_total {
                // 换段把「本段已写字节」清零了，这不是速度掉到 0，是计数器重置。
                // 照常算就会得到 0 Mbps、下一拍又弹回原值，曲线上就是一个坑。
                // 这一拍只刷文件大小，速度沿用上一次的值。
                last_upd = Instant::now();
                last_total = 0;
                if let Ok(mut app) = core_prog.lock() {
                    if let Some(r) = app.rooms.iter_mut().find(|r| r.room_id == room_id) {
                        r.file_size = seg_bytes;
                        r.total_bytes = total_all + session_bytes;
                    }
                }
                return;
            }
            let dt = last_upd.elapsed().as_secs_f64();
            let mbps =
                (session_bytes.saturating_sub(last_total)) as f64 / dt.max(0.001) / 1_048_576.0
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
                hook_seg.send_v1(
                    room_id, &anchor_c, &title_c, &rel, s.bytes, &open_s, &close_s,
                );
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

        // 看门狗：拉流空闲超过 timingWatchdogTimeout（毫秒）就当断流。
        // 靠的是 client 的读空闲超时——流持续吐字节就不会被砍，挂住不吐才会到时返回错误。
        // 单独建一个 client 是为了不把普通 API 请求也套上这个（更短的）超时。
        let stream_client = {
            let app = core.lock().unwrap();
            let ms = app
                .cfg
                .i64_opt("timingWatchdogTimeout")
                .clamp(1000, 600_000) as u64;
            bili::NetCfg::from_store(&app.cfg).stream_client(Duration::from_millis(ms))
        };

        // 标题切段：cuttingByTitle，默认关，房间级可覆盖。
        // FLV 与 HLS 两条路径共用，切点分别落在 FLV 关键帧 / HLS 关键帧分片上。
        let cut_by_title = {
            let app = core.lock().unwrap();
            app.eff_bool(room_id, "cuttingByTitle")
        };
        let core_title = core.clone();
        let title_of = move || {
            let app = core_title.lock().unwrap();
            app.rooms
                .iter()
                .find(|r| r.room_id == room_id)
                .and_then(|r| r.live_title.clone())
                .unwrap_or_default()
        };

        // 手动切片开关：房间被删掉时 Arc 还在，引擎那边照样能读完置位请求
        let split_req = {
            let app = core.lock().unwrap();
            app.rooms
                .iter()
                .find(|r| r.room_id == room_id)
                .map(|r| r.split_req.clone())
                .unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)))
        };

        let res = if is_hls {
            crate::hls::record_hls(
                &stream_client,
                &play.url,
                limits,
                &stop,
                &split_req,
                cut_by_title,
                title_of,
                &mut next_path_fn,
                &mut progress_fn,
                &mut seg_hook,
            )
        } else {
            // flvWriteMetadata（默认开）：把主播/标题/分区写进 onMetaData，
            // 关掉就完全保留源站元数据。HLS 是 fMP4 分片，没有 FLV 那套 script tag。
            let meta_info = {
                let app = core.lock().unwrap();
                if app.eff_bool(room_id, "flvWriteMetadata") {
                    let room = app.rooms.iter().find(|r| r.room_id == room_id);
                    let host = play
                        .url
                        .split("://")
                        .nth(1)
                        .and_then(|s| s.split('/').next())
                        .unwrap_or("")
                        .to_string();
                    Some(crate::session::MetaInfo {
                        title: room.and_then(|r| r.live_title.clone()).unwrap_or_default(),
                        anchor: room.and_then(|r| r.anchor_name.clone()).unwrap_or_default(),
                        room_id: real_id,
                        area: room.map(|r| r.area.clone()).unwrap_or_default(),
                        stream_host: host,
                    })
                } else {
                    None
                }
            };
            // 两个 FLV 切段开关（官方 flvProcessor* 键），默认都关，房间级可覆盖：
            // 关着就是「只在序列头真的换了才切」，与之前的实测行为一致。
            let (split_on_script_tag, disable_split_on_annexb) = {
                let app = core.lock().unwrap();
                (
                    app.eff_bool(room_id, "flvProcessorSplitOnScriptTag"),
                    app.eff_bool(room_id, "flvProcessorDisableSplitOnH264AnnexB"),
                )
            };
            crate::session::record_session(
                &stream_client,
                &play.url,
                limits,
                &stop,
                &split_req,
                raw_mode,
                cut_by_title,
                meta_info.as_ref(),
                split_on_script_tag,
                disable_split_on_annexb,
                title_of,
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
                let base = reconnect_delay(&app.cfg);
                let backoff = base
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
            _ => {
                let d = {
                    let app = core.lock().unwrap();
                    reconnect_delay(&app.cfg)
                };
                std::thread::sleep(d)
            }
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
            let mine = r
                .stop
                .as_ref()
                .map(|s| Arc::ptr_eq(s, &stop))
                .unwrap_or(false);
            if mine {
                r.stop = None;
            }
            r.recording = false;
            r.rec_started = None;
            r.last_mbps = 0.0;
        }
        app.log(
            "Info",
            format!("房间 {} 录制线程结束，累计 {}", room_id, total_all),
        );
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
        let bad =
            matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (c as u32) < 0x20;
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

#[cfg(test)]
mod timing_tests {
    use super::*;
    use serde_json::json;

    /// 轮询与重连间隔必须来自配置，而不是写死的 5s / 3s
    #[test]
    fn poll_and_reconnect_follow_config() {
        let mut s = crate::config_api::ConfigStore::new();
        assert_eq!(
            poll_interval(&s),
            Duration::from_secs(180),
            "C# 默认 180 秒"
        );
        assert_eq!(
            reconnect_delay(&s),
            Duration::from_millis(6000),
            "C# 默认 6000 毫秒"
        );

        s.patch(&json!({
            "optionalTimingCheckInterval": { "hasValue": true, "value": 30 },
            "optionalTimingStreamRetry": { "hasValue": true, "value": 2000 }
        }));
        assert_eq!(poll_interval(&s), Duration::from_secs(30));
        assert_eq!(reconnect_delay(&s), Duration::from_millis(2000));
    }

    /// 边界：0 回落默认，过小/过大被钳住，不能让轮询变忙等或变永不
    #[test]
    fn poll_and_reconnect_are_clamped() {
        let mut s = crate::config_api::ConfigStore::new();
        s.patch(&json!({
            "optionalTimingCheckInterval": { "hasValue": true, "value": 0 },
            "optionalTimingStreamRetry": { "hasValue": true, "value": 1 }
        }));
        assert_eq!(poll_interval(&s), Duration::from_secs(180), "0 回落默认");
        assert_eq!(
            reconnect_delay(&s),
            Duration::from_millis(500),
            "过小钳到 0.5 秒"
        );

        s.patch(&json!({
            "optionalTimingCheckInterval": { "hasValue": true, "value": 999999 },
            "optionalTimingStreamRetry": { "hasValue": true, "value": 9999999 }
        }));
        assert_eq!(poll_interval(&s), Duration::from_secs(3600), "上限 1 小时");
        assert_eq!(
            reconnect_delay(&s),
            Duration::from_millis(600_000),
            "上限 10 分钟"
        );
    }

    /// timingStreamRetryNoQn 的单位是**秒**，与 timingStreamRetry 的毫秒不同，
    /// 搞错就会把 90 秒变成 90 毫秒，取流接口被空打
    #[test]
    fn no_qn_delay_uses_seconds() {
        let mut s = crate::config_api::ConfigStore::new();
        assert_eq!(no_qn_delay(&s), Duration::from_secs(90), "C# 默认 90 秒");

        s.patch(&json!({ "optionalTimingStreamRetryNoQn": { "hasValue": true, "value": 30 } }));
        assert_eq!(no_qn_delay(&s), Duration::from_secs(30));

        s.patch(&json!({ "optionalTimingStreamRetryNoQn": { "hasValue": true, "value": 0 } }));
        assert_eq!(no_qn_delay(&s), Duration::from_secs(90), "0 回落默认");

        s.patch(&json!({ "optionalTimingStreamRetryNoQn": { "hasValue": true, "value": 999999 } }));
        assert_eq!(no_qn_delay(&s), Duration::from_secs(3600), "上限 1 小时");
    }
}

#[cfg(test)]
mod title_filter_tests {
    use super::*;

    fn filters(patterns: &[&str]) -> Vec<regex::Regex> {
        patterns
            .iter()
            .map(|p| regex::Regex::new(p).unwrap())
            .collect()
    }

    #[test]
    fn no_rules_never_blocks() {
        assert!(!title_blocked(&[], Some("随便什么标题")));
    }

    #[test]
    fn empty_title_is_allowed() {
        assert!(!title_blocked(&filters(&["广告"]), None));
        assert!(!title_blocked(&filters(&["广告"]), Some("")));
    }

    #[test]
    fn any_pattern_hit_blocks() {
        let f = filters(&["广告", "抽奖"]);
        assert!(title_blocked(&f, Some("今晚抽奖送显卡")));
        assert!(!title_blocked(&f, Some("今晚打排位")));
    }

    #[test]
    fn regex_syntax_works_not_just_substring() {
        let f = filters(&[r"^【广告】", r"\d{3,}连"]);
        assert!(title_blocked(&f, Some("【广告】代练上分")));
        assert!(!title_blocked(&f, Some("聊聊天【广告】")));
        assert!(title_blocked(&f, Some("冲个123连")));
    }

    #[test]
    fn bad_pattern_is_dropped_at_compile_time() {
        // 真走生产用的编译函数：非法正则被丢掉，合法的一个不少，也不该留住所有标题
        let f = compile_title_filters(Some("([\n广告\n\n  \n抽奖"));
        assert_eq!(f.len(), 2, "只该留住两条合法规则");
        assert!(title_blocked(&f, Some("今晚抽奖")));
        assert!(!title_blocked(&f, Some("今晚打排位")));
        // 没配、配了空串都得到空表
        assert!(compile_title_filters(None).is_empty());
        assert!(compile_title_filters(Some("   \n\n")).is_empty());
    }
}

#[cfg(test)]
mod cover_tests {
    use super::*;

    #[test]
    fn cover_ext_handles_query_and_odd_suffix() {
        assert_eq!(cover_ext("https://i0.hdslb.com/bfs/live/a.jpg"), ".jpg");
        assert_eq!(cover_ext("https://x/y.png?x-oss-process=1"), ".png");
        assert_eq!(cover_ext("https://x/y.webp#frag"), ".webp");
        assert_eq!(cover_ext("https://x/y"), ".jpg");
        assert_eq!(cover_ext("https://x/y.verylongext"), ".jpg");
    }

    #[test]
    fn save_cover_writes_beside_video() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                use std::io::{Read, Write};
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let body: &[u8] = b"\xFF\xD8\xFFfakejpeg";
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: image/jpeg\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(body);
            }
        });
        let dir = std::env::temp_dir().join(format!("rscv_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("a.flv");
        let url = format!("http://{}/cover.jpg", addr);
        let got = save_cover_file(&crate::bili::client(), &url, &video).expect("应当下载成功");
        assert_eq!(got.file_name().unwrap(), "a.cover.jpg");
        assert_eq!(std::fs::read(&got).unwrap(), b"\xFF\xD8\xFFfakejpeg");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod session_switch_tests {
    use super::*;

    /// 手动「停止」只关这一场：autoRecord 不能被带走，下播后下一场照样自动录
    #[test]
    fn manual_stop_ends_only_this_session() {
        let mut r = crate::RoomState::new(1, true);
        r.live_status = 1;
        assert!(should_record(&r), "自动录制开着且在播，应该录");

        r.auto_session = false; // 用户点了停止
        assert!(!should_record(&r), "这一场停了就不该再开录");
        assert!(r.auto_record, "长期开关不能被动过");

        // 下播：轮询会把「这一场」按长期开关复位
        r.live_status = 0;
        if r.live_status != 1 {
            r.auto_session = r.auto_record;
        }
        r.live_status = 1;
        assert!(should_record(&r), "下一场开播要恢复自动录制");
    }

    /// 真正关掉自动录制（autoRecord=false）时，这一场也不该录
    #[test]
    fn disabling_auto_record_blocks_both() {
        let mut r = crate::RoomState::new(1, false);
        r.live_status = 1;
        r.auto_session = false;
        assert!(!should_record(&r));
        // 标题被过滤同样不录，哪怕开关都开着
        r.auto_record = true;
        r.auto_session = true;
        r.title_blocked = true;
        assert!(!should_record(&r));
    }
}
