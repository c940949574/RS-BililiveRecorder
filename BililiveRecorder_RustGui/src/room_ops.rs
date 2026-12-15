//! 房间相关的业务动作：解析输入、探测房间号、添加、筛选、批量操作、轮询、播放。
//! 界面绘制在 room_card / room_list，这里只有状态和请求。

use crate::*;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// 解析 `RS_AUTO_PLAY` 的值：`720` / `360` / `src`（或空）→ 起播档位。
/// 也接受 `房间号:档位` 的形式，指定播哪个房间（无论它有没有在录）。
/// 认不出来就返回 None，交给默认行为（原始分辨率、优先在录的房间）。
fn auto_play_spec(spec: &str) -> (Option<i64>, Option<player::Quality>) {
    let mut room = None;
    let mut rest = spec.trim();
    if let Some((head, tail)) = rest.split_once(':') {
        if let Ok(id) = head.trim().parse::<i64>() {
            room = Some(id);
            rest = tail.trim();
        }
    } else if let Some(q) = quality_of(rest) {
        // 只写 720 / 360 / src：表示档位，不是房间号
        return (None, Some(q));
    } else if let Ok(id) = rest.parse::<i64>() {
        // 只写房间号：表示播这个房间自己的档位（默认画质）
        return (Some(id), None);
    }
    (room, quality_of(rest))
}

/// 档位字符串 → Quality；认不出来返回 None
fn quality_of(s: &str) -> Option<player::Quality> {
    match s.trim().to_ascii_lowercase().as_str() {
        "720" | "p720" => Some(player::Quality::P720),
        "360" | "p360" => Some(player::Quality::P360),
        "src" | "source" => Some(player::Quality::Source),
        _ => None,
    }
}

impl App {
    // ---------- 房间列表 ----------

    /// 从「纯数字 / 直播间链接 / 带 room_id 参数的链接」里取出房间号
    pub(crate) fn parse_room_input(raw: &str) -> Result<i64, String> {
        let s = raw.trim();
        if s.is_empty() {
            return Err("请输入房间号或直播间链接".into());
        }
        if let Ok(v) = s.parse::<i64>()
            && v > 0
        {
            return Ok(v);
        }
        let lower = s.to_ascii_lowercase();
        if lower.contains("space.bilibili.com") {
            return Err("这是主播主页链接，请填直播间链接或房间号".into());
        }
        for marker in ["live.bilibili.com/", "room_id=", "roomid="] {
            if let Some(pos) = lower.find(marker) {
                let rest = &s[pos + marker.len()..];
                // 先看路径段：/12345、/blanc/12345、/h5/12345（h5 这种带数字的前缀不能直接取）
                let path = rest.split(['?', '#']).next().unwrap_or(rest);
                for seg in path.split('/') {
                    if !seg.is_empty()
                        && seg.chars().all(|c| c.is_ascii_digit())
                        && let Ok(v) = seg.parse::<i64>()
                        && v > 0
                    {
                        return Ok(v);
                    }
                }
                // 再看 ?room_id=12345 这类参数
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(v) = digits.parse::<i64>()
                    && v > 0
                {
                    return Ok(v);
                }
            }
        }
        Err("没认出房间号：支持纯数字、https://live.bilibili.com/12345 这类链接".into())
    }

    /// 探一下房间是否真实存在（走 B 站公开接口，不需要登录，也不依赖录制核心）
    pub(crate) fn probe_room(id: i64) -> RoomProbe {
        let http = match reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(6))
            .user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            )
            .build()
        {
            Ok(c) => c,
            Err(e) => return RoomProbe::Unknown(format!("创建请求失败：{e}")),
        };

        let init: Value = match http
            .get("https://api.live.bilibili.com/room/v1/Room/room_init")
            .query(&[("id", id.to_string())])
            .header("Referer", "https://live.bilibili.com/")
            .send()
            .and_then(|r| r.json())
        {
            Ok(v) => v,
            Err(e) => return RoomProbe::Unknown(format!("请求 B 站失败：{e}")),
        };

        let code = init.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            let msg = init
                .get("message")
                .or_else(|| init.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("B 站没有这个直播间");
            return RoomProbe::Invalid(format!("{msg}（房间 {id}）"));
        }

        let real = init
            .pointer("/data/room_id")
            .and_then(Value::as_i64)
            .unwrap_or(id);
        let live = init
            .pointer("/data/live_status")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        // 主播名拿不到不影响添加，失败就当空
        let uname = http
            .get("https://api.live.bilibili.com/live_user/v1/UserInfo/get_anchor_in_room")
            .query(&[("roomid", real.to_string())])
            .header("Referer", "https://live.bilibili.com/")
            .send()
            .and_then(|r| r.json::<Value>())
            .ok()
            .and_then(|v| {
                v.pointer("/data/info/uname")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();

        RoomProbe::Valid {
            room_id: real,
            uname,
            live,
        }
    }

    /// 校验 → 去重 → 调核心添加，结果写进状态栏
    pub(crate) fn try_add_room(&mut self) -> Result<(), String> {
        let id = Self::parse_room_input(&self.add_room_input)?;
        let mut real = id;
        let mut note = String::new();
        match Self::probe_room(id) {
            RoomProbe::Invalid(msg) => return Err(msg),
            RoomProbe::Valid {
                room_id,
                uname,
                live,
            } => {
                real = room_id;
                if !uname.is_empty() {
                    note = format!(
                        "，主播 {uname}{}",
                        if live == 0 { "（未开播）" } else { "" }
                    );
                }
                if real != id {
                    note.push_str(&format!("，短号 {id} 对应 {real}"));
                }
            }
            RoomProbe::Unknown(e) => note = format!("，未能校验（{e}）"),
        }
        if self
            .rooms
            .iter()
            .any(|r| r.room_id == real || r.room_id == id)
        {
            return Err(format!("房间 {real} 已经在列表里了"));
        }
        self.client
            .add_room(id, true)
            .map_err(|e| format!("添加失败：{e}"))?;
        self.status = format!("已添加房间 {real}{note}");
        self.add_room_input.clear();
        Ok(())
    }

    pub(crate) fn visible_rooms(&self) -> Vec<Room> {
        let query = self.search.trim().to_lowercase();
        let mut list: Vec<Room> = self
            .rooms
            .iter()
            .filter(|r| {
                match self.filter {
                    1 if !r.recording => return false,
                    2 if !r.streaming => return false,
                    3 if r.recording || r.streaming => return false,
                    _ => {}
                }
                if query.is_empty() {
                    return true;
                }
                let haystack = format!(
                    "{} {} {} {}",
                    r.name.as_deref().unwrap_or(""),
                    r.title.as_deref().unwrap_or(""),
                    r.room_id,
                    r.short_id
                )
                .to_lowercase();
                haystack.contains(&query)
            })
            .cloned()
            .collect();

        match self.sort_mode {
            1 => list.sort_by_key(|r| r.room_id),
            2 => list.sort_by_key(|r| {
                (
                    if r.recording {
                        0
                    } else if r.streaming {
                        1
                    } else {
                        2
                    },
                    r.room_id,
                )
            }),
            _ => {}
        }
        list
    }

    pub(crate) fn batch(&mut self, action: &str) {
        let rooms = self.rooms.clone();
        if rooms.is_empty() {
            self.status = "还没有房间".into();
            return;
        }
        let (mut ok, mut fail) = (0usize, 0usize);
        for room in &rooms {
            let key = room.key();
            let res = match action {
                "refresh_all" => self.client.refresh(&key),
                "start_all" => {
                    if room.recording {
                        Ok(())
                    } else {
                        self.client.start(&key)
                    }
                }
                "stop_all" => {
                    if room.recording {
                        self.client.stop(&key)
                    } else {
                        Ok(())
                    }
                }
                "auto_on" => self.client.set_auto_record(room.room_id, true),
                "auto_off" => self.client.set_auto_record(room.room_id, false),
                _ => Ok(()),
            };
            match res {
                Ok(()) => ok += 1,
                Err(_) => fail += 1,
            }
        }
        let label = match action {
            "refresh_all" => "刷新全部",
            "start_all" => "全部开始",
            "stop_all" => "全部停止",
            "auto_on" => "全部开启自动录制",
            "auto_off" => "全部关闭自动录制",
            _ => action,
        };
        self.status = if fail == 0 {
            format!("{label}：{ok} 个房间")
        } else {
            format!("{label}：成功 {ok}，失败 {fail}")
        };
        self.last_poll = Instant::now() - Duration::from_secs(10);
    }

    pub(crate) fn poll(&mut self) {
        match self.client.get_rooms() {
            Ok(rooms) => {
                if self.poll_error.is_some() {
                    self.poll_error = None;
                }
                self.rooms = rooms;
                // 写盘速度按两次轮询之间「总写入字节」的增量算：
                // 核心给的 diskMBps 是瞬时值（1MB 写在毫秒级里完成，会飙到几百 MB/s），看着不像人话。
                // 卡片和曲线都是直接读 io_stats.disk_mbps，所以算完要写回去。
                let now = Instant::now();
                let mut rates: HashMap<String, f64> = HashMap::new();
                let mut seen_now: Vec<(String, i64)> = Vec::new();
                for r in &self.rooms {
                    let key = r.key();
                    let bytes = r.recording_stats.total_output_bytes;
                    let rate = self
                        .disk_seen
                        .get(&key)
                        .and_then(|(pb, pt)| {
                            let dt = now.duration_since(*pt).as_secs_f64();
                            if bytes >= *pb && dt > 0.3 {
                                Some((bytes - *pb) as f64 / dt / 1048576.0)
                            } else {
                                None
                            }
                            // 还没攒到两轮样本时用网络码率顶上，比核心的毫秒级瞬时值靠谱
                        })
                        .unwrap_or(r.io_stats.network_mbps);
                    rates.insert(key.clone(), rate);
                    if r.recording {
                        seen_now.push((key, bytes));
                    }
                }
                for r in &mut self.rooms {
                    if r.recording {
                        if let Some(v) = rates.get(&r.key()) {
                            r.io_stats.disk_mbps = *v;
                        }
                    } else {
                        r.io_stats.disk_mbps = 0.0;
                    }
                }
                for r in &self.rooms {
                    let key = r.key();
                    let rate = rates.get(&key).copied().unwrap_or(0.0);
                    let s = self
                        .series
                        .entry(key)
                        .or_insert_with(|| Series::new(self.cfg.max_points));
                    if r.recording {
                        s.push(Sample {
                            time: now_secs(),
                            mbps: r.io_stats.network_mbps,
                            disk_mbps: rate,
                        });
                        // 换段那轮总字节没动会差分出一个 0，把孤立的单点补回去
                        s.smooth_last_dip();
                    } else {
                        s.clear();
                    }
                }
                for (k, b) in seen_now {
                    self.disk_seen.insert(k, (b, now));
                }
                let keys: Vec<String> = self.series.keys().cloned().collect();
                for k in keys {
                    if !self.rooms.iter().any(|r| r.key() == k) {
                        self.series.remove(&k);
                    }
                }
                // 调试用：设了 RS_AUTO_PLAY 就自动打开第一个在录房间的播放窗口。
                // 值写 720 / 360 / src 可以顺带指定起播档位（不写就按默认的原始分辨率），
                // 这样测各档位的真实开销时不用鼠标点档位按钮。
                // 只能开一次：用户点了 X 之后 player 变成 None，如果这里每轮都补开，
                // 窗口会在 2 秒内又冒出来，看起来就是"点 X 关不掉"。
                if !self.auto_play_done
                    && self.player.is_none()
                    && std::env::var_os("RS_AUTO_PLAY").is_some()
                {
                    // 优先播正在录的房间；调试时如果一个都没在录，就退而播已有的录播文件，
                    // 这样调渲染/播放开销不用等主播开播
                    let spec = std::env::var("RS_AUTO_PLAY").unwrap_or_default();
                    let (want_room, want_q) = auto_play_spec(&spec);
                    let target = match want_room {
                        Some(id) => self.rooms.iter().find(|r| r.room_id == id).cloned(),
                        None => self
                            .rooms
                            .iter()
                            .find(|r| r.recording)
                            .cloned()
                            .or_else(|| {
                                self.rooms
                                    .iter()
                                    .find(|r| self.find_recording_file(r).is_some())
                                    .cloned()
                            }),
                    };
                    if let Some(r) = target {
                        self.play_current_q(&r, want_q);
                        self.auto_play_done = true;
                    }
                }
            }
            Err(e) => {
                self.rooms.clear();
                // 同一个错误只记一次，避免日志刷屏
                if self.poll_error.as_deref() != Some(e.as_str()) {
                    self.gui_log(&format!("拉取房间列表失败：{e}"));
                }
                self.poll_error = Some(e);
            }
        }
        // 首次连通后探测核心的工作目录；探测不到说明连的是旧版核心，明确警告而不是默默找错文件
        if self.api_workdir.is_none() && !self.rooms.is_empty() {
            match self.client.get_workdir() {
                Ok(wd) if !wd.trim().is_empty() => {
                    self.api_workdir = Some(wd);
                    self.gui_log(&format!(
                        "录制核心工作目录：{}",
                        self.api_workdir.as_deref().unwrap_or("")
                    ));
                }
                _ => {
                    let warn = "连接的录制核心是旧版本（没有工作目录接口）——「播放」可能找不到正在录的文件。请关闭它并重启本程序以使用自带核心。";
                    if self.poll_error.as_deref() != Some(warn) {
                        self.gui_log(warn);
                    }
                    self.poll_error = Some(warn.to_string());
                }
            }
        }
        if self.show_logs
            && let Ok(logs) = self.client.fetch_logs()
        {
            self.logs = logs;
        }
    }

    pub(crate) fn act(&mut self, key: &str, action: &str) {
        let result = match action {
            "start" => self.client.start(key),
            "stop" => self.client.stop(key),
            "split" => self.client.split(key),
            "refresh" => self.client.refresh(key),
            "delete" => self.client.delete(key),
            _ => Ok(()),
        };
        let label = match action {
            "start" => "开始录制",
            "stop" => "停止录制",
            "split" => "切片",
            "refresh" => "刷新",
            "delete" => "删除房间",
            _ => action,
        };
        self.status = match result {
            Ok(()) => format!("{label}成功"),
            Err(e) => format!("{label}失败：{e}"),
        };
        self.last_poll = Instant::now() - Duration::from_secs(10);
    }

    /// 打开内嵌播放器。播放列表、解码、切片衔接都在 player 模块里，
    /// 这里只负责确定保存目录和起播文件。
    pub(crate) fn play_current(&mut self, room: &Room) {
        self.play_current_q(room, None);
    }

    /// 起播，顺带指定档位。档位必须在这里就传给 ffmpeg——起播后再改 `quality` 字段
    /// 只是改了状态，要不要重启解码是另一回事，命令行已经按原尺寸发出去了。
    pub(crate) fn play_current_q(&mut self, room: &Room, quality: Option<player::Quality>) {
        // 每次点播放前刷新一次真实工作目录（本地缓存失效也无妨，localhost 调用很快）
        if let Ok(wd) = self.client.get_workdir()
            && !wd.trim().is_empty()
        {
            self.api_workdir = Some(wd);
        }
        // ffmpeg 只是兜底，不是起播前提：默认链路是纯 Rust（自带 demux + MF 硬解 + interop 上屏），
        // 尺寸/时长/帧率都从解码器那边拿，不经过 ffprobe。没有 ffmpeg 也要能播，
        // 否则一台没放过 ffmpeg 的机器会连 H.264 都打不开。
        let found = player::find_ffmpeg(&self.exe_dir, &self.cfg.player_path);
        let no_ffmpeg = found.is_none();
        let ffmpeg = found.unwrap_or_else(|| PathBuf::from("ffmpeg"));
        let start = self.find_recording_file(room);
        let title = room.display_name().to_string();
        let ids = vec![room.room_id.to_string(), room.short_id.to_string()];
        self.player = Some(std::sync::Arc::new(std::sync::Mutex::new({
            let mut p = player::Player::start_with(
                ffmpeg,
                self.record_root(),
                ids,
                title.clone(),
                start,
                quality.unwrap_or(player::Quality::Source),
            );
            // 弹幕浓淡跟着设置走（默认 0.50），底栏滑块改了只影响这一场
            p.dm_alpha = self.cfg.player_dm_alpha.clamp(0.15, 1.0);
            p.no_ffmpeg = no_ffmpeg;
            p
        })));
        // 每开一个新播放器就换一块新牌子，别让上一场的"已关闭"把这场秒杀
        self.player_close = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.player_born = Instant::now();
        self.status = if no_ffmpeg {
            format!("播放窗口：{title}（没找到 ffmpeg.exe，只走纯 Rust 解码，非 AAC 音轨会没声音）")
        } else {
            format!("播放窗口：{title}（切片处自动接上）")
        };
    }

    /// 实际录制目录：核心报告的工作目录优先，其次界面设置里的保存目录
    pub(crate) fn record_root(&self) -> PathBuf {
        self.api_workdir
            .as_deref()
            .map(|s| s.trim_matches('"').trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| self.work_dir())
    }

    /// 播放器解析顺序：设置里填的路径 → 程序同目录的 ffplay.exe → 系统默认关联。
    /// 内嵌播放上线后前端不再调用它，保留给外部播放器回退用。
    #[allow(dead_code)]
    pub(crate) fn resolve_player(&self) -> launcher::PlayerChoice {
        let p = self.cfg.player_path.trim_matches('"').trim();
        if !p.is_empty() {
            let path = PathBuf::from(p);
            if path.is_file() {
                return launcher::PlayerChoice::for_path(path);
            }
        }
        let local = self.exe_dir.join("ffplay.exe");
        if local.is_file() {
            return launcher::PlayerChoice::Ffplay(local);
        }
        launcher::PlayerChoice::System
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RS_AUTO_PLAY 的值要能选档位和房间，认不出来的不能瞎猜（会悄悄改变画质）
    #[test]
    fn auto_play_spec_picks_room_and_quality() {
        assert_eq!(auto_play_spec("720"), (None, Some(player::Quality::P720)));
        assert_eq!(
            auto_play_spec(" P360 "),
            (None, Some(player::Quality::P360))
        );
        assert_eq!(auto_play_spec("src"), (None, Some(player::Quality::Source)));
        // 房间号:档位 —— 测渲染开销时用来钉死同一份录播
        assert_eq!(
            auto_play_spec("1743783069:720"),
            (Some(1743783069), Some(player::Quality::P720))
        );
        assert_eq!(auto_play_spec("1743783069"), (Some(1743783069), None));
        // 纯数字且不是档位：当作房间号（找不到这个房间就不会起播，安全）
        assert_eq!(auto_play_spec("1"), (Some(1), None));
        // 空串和乱写都当没设置
        assert_eq!(auto_play_spec(""), (None, None));
        assert_eq!(auto_play_spec("abc"), (None, None));
    }
}
