mod api;
mod audio;
mod config;
mod launcher;
mod player;
mod series;
mod plot_math;
mod theme;
mod util;
mod widgets;
mod recording;
mod dialogs;
mod logs_panel;
mod config_edit;

mod room_card;
mod settings_panel;
mod sparkline;
use api::{ApiClient, Room};
use config::Kind;
use eframe::egui;
use launcher::Launcher;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use series::{Sample, Series};
use plot_math::{chaikin, extrapolate, fading_tail};
use theme::{apply_style, follows_system, install_chinese_font, next_theme_mode, read_system_dark, theme_dark_for, Theme};
use util::{chrono_like_stamp, civil_from_days, clock_label, fmt_finite, now_secs, short_time, DEFAULT_PORT};
use widgets::{card_ghost_btn, card_icon_btn, card_legend, card_rec_btn, load_auto_icon, weak_text};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};


/// 持久化到 data/gui-settings.json 的设置
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Config {
    base_url: String,
    username: String,
    password: String,
    poll_ms: u64,
    max_points: usize,
    ma_short: usize,
    ma_long: usize,
    auto_launch: bool,
    /// ffmpeg 位置（ffmpeg.exe / ffplay.exe / 目录都认）；空 = 用程序同目录
    player_path: String,
    /// 播放器窗口 [左, 上, 宽, 高]；播放器退出时自动记住，下次按此打开
    player_geometry: Option<[i32; 4]>,
    /// 录制文件保存目录；空 = 程序同目录下的「录播文件」
    work_dir: String,
    /// 点关闭按钮时只最小化，录制核心继续跑（从任务栏点回来即可）
    minimize_on_close: bool,
    /// 界面配色：system 跟随系统 / dark 深色 / light 浅色；手动选过就不再跟系统
    theme_mode: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: format!("http://localhost:{DEFAULT_PORT}"),
            username: String::new(),
            password: String::new(),
            poll_ms: 2000,
            max_points: 180,
            ma_short: 3,
            ma_long: 10,
            auto_launch: true,
            player_path: String::new(),
            player_geometry: None,
            work_dir: String::new(),
            minimize_on_close: false,
            theme_mode: "system".into(),
        }
    }
}

/// 录制核心的全局设置界面状态
#[derive(Clone)]
struct FieldState {
    /// 是否覆盖默认值（对应核心的 hasValue）
    enabled: bool,
    /// 当前值；未覆盖时这里放的是默认值，只用于展示
    value: Value,
}

struct SettingsState {
    loaded: bool,
    error: Option<String>,
    fields: std::collections::HashMap<&'static str, FieldState>,
    defaults: std::collections::HashMap<&'static str, Value>,
    template_check: Option<api::TemplateCheck>,
    template_check_error: Option<String>,
    note: Option<String>,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            loaded: false,
            error: None,
            fields: std::collections::HashMap::new(),
            defaults: std::collections::HashMap::new(),
            template_check: None,
            template_check_error: None,
            note: None,
        }
    }
}

/// 单个房间的设置弹窗
struct RoomDialog {
    key: String,
    room_id: i64,
    name: String,
    auto_record: bool,
    fields: std::collections::HashMap<&'static str, FieldState>,
    /// 每个字段「跟随全局」时继承到的值，仅用于展示
    defaults: std::collections::HashMap<&'static str, Value>,
    loaded: bool,
    error: Option<String>,
    note: Option<String>,
}

/// 导入旧设置时识别出的文件类型
#[derive(Clone, Copy, PartialEq)]
enum ImportKind {
    /// 录制核心的 config.json（含 Global + Rooms）
    Core,
    /// 界面自己的 gui-settings.json
    Gui,
}

/// 添加房间前的探测结果
enum RoomProbe {
    /// 房间存在：真实房间号、主播名、开播状态
    Valid { room_id: i64, uname: String, live: i64 },
    /// B 站明确说没有这个房间
    Invalid(String),
    /// 网络等问题，无法判断：只提示，不拦添加
    Unknown(String),
}

/// 选好文件后先预览，确认了才真正覆盖
#[derive(Clone)]
struct ImportPreview {
    path: PathBuf,
    file_name: String,
    kind: ImportKind,
    /// 展示给用户的一句话说明，例如「核心配置：3 个房间，全局设置 12 项」
    summary: String,
    /// 导入核心配置后是否要重启核心
    restart_core: bool,
}

/// 把旧的核心配置复制成 data/config.json，原来的文件先备份；返回备份文件路径
fn import_core_config(src: &Path, target: &Path) -> Result<Option<PathBuf>, String> {
    let text = std::fs::read_to_string(src).map_err(|e| format!("读取 {} 失败：{e}", src.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("不是合法的 JSON：{e}"))?;
    let looks_core = v.get("Global").is_some()
        || v.get("Rooms").is_some()
        || v.get("global").is_some()
        || v.get("rooms").is_some();
    if !looks_core {
        return Err("文件里没有 Global / Rooms，不像是录制核心的 config.json".into());
    }
    let dir = target.parent().ok_or_else(|| "目标路径没有父目录".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败：{e}", dir.display()))?;
    let backup = if target.exists() {
        let b = dir.join(format!("config.json.bak-{}", chrono_like_stamp()));
        std::fs::copy(target, &b).map_err(|e| format!("备份现有配置失败：{e}"))?;
        Some(b)
    } else {
        None
    };
    std::fs::copy(src, target).map_err(|e| format!("写入 {} 失败：{e}", target.display()))?;
    Ok(backup)
}

/// 从配置里的房间对象取出房间号，兼容 数字 / {"Value": n} / {"HasValue":true,"Value":n} 三种写法
fn config_room_id(room: &Value) -> Option<i64> {
    let raw = room
        .get("RoomId")
        .or_else(|| room.get("roomId"))
        .or_else(|| room.get("room_id"))?;
    if let Some(n) = raw.as_i64() {
        return Some(n);
    }
    if let Some(n) = raw.as_u64() {
        return Some(n as i64);
    }
    let inner = raw.get("Value").or_else(|| raw.get("value"))?;
    inner.as_i64().or_else(|| inner.as_u64().map(|u| u as i64))
}

/// 只导入旧配置里的房间：保留现有全局设置，按房间号去重后追加。
/// 返回 (新增数, 跳过数, 备份文件)
fn import_core_rooms(src: &Path, target: &Path) -> Result<(usize, usize, Option<PathBuf>), String> {
    let text = std::fs::read_to_string(src).map_err(|e| format!("读取 {} 失败：{e}", src.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("不是合法的 JSON：{e}"))?;
    let incoming = v
        .get("Rooms")
        .or_else(|| v.get("rooms"))
        .and_then(|r| r.as_array())
        .cloned()
        .ok_or_else(|| "文件里没有 Rooms / rooms 数组".to_string())?;
    if incoming.is_empty() {
        return Err("这个配置里没有房间".into());
    }

    let mut current: Value = if target.exists() {
        let t = std::fs::read_to_string(target).map_err(|e| format!("读取现有配置失败：{e}"))?;
        serde_json::from_str(&t).map_err(|e| format!("现有配置不是合法 JSON：{e}"))?
    } else {
        json!({ "version": 3, "global": {}, "rooms": [] })
    };

    // 跟着现有文件的大小写走，避免凭空多出一个 Rooms 键
    let key = if current.get("rooms").is_some() { "rooms" } else { "Rooms" };
    let mut merged: Vec<Value> = match current.get(key) {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let mut have: Vec<i64> = merged.iter().filter_map(config_room_id).collect();

    let mut added = 0usize;
    let mut skipped = 0usize;
    for room in incoming {
        match config_room_id(&room) {
            Some(id) if !have.contains(&id) => {
                have.push(id);
                merged.push(room);
                added += 1;
            }
            _ => skipped += 1,
        }
    }
    if added == 0 {
        return Ok((0, skipped, None));
    }

    current[key] = Value::Array(merged);
    let dir = target.parent().ok_or_else(|| "目标路径没有父目录".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败：{e}", dir.display()))?;
    let backup = if target.exists() {
        let b = dir.join(format!("config.json.bak-{}", chrono_like_stamp()));
        std::fs::copy(target, &b).map_err(|e| format!("备份现有配置失败：{e}"))?;
        Some(b)
    } else {
        None
    };
    let out = serde_json::to_string_pretty(&current).map_err(|e| format!("序列化配置失败：{e}"))?;
    std::fs::write(target, out).map_err(|e| format!("写入 {} 失败：{e}", target.display()))?;
    Ok((added, skipped, backup))
}

struct App {
    cfg: Config,
    client: ApiClient,
    launcher: Launcher,
    th: Theme,
    last_theme_check: Instant,
    exe_dir: PathBuf,
    work_dir_str: String,
    rooms: Vec<Room>,
    series: HashMap<String, Series>,
    last_poll: Instant,
    /// 最近一次拉取房间列表失败的原因；成功后清空
    poll_error: Option<String>,
    status: String,
    add_room_input: String,
    show_settings: bool,
    show_logs: bool,
    /// 从核心 API 拿到的真实录播文件目录（连上外部核心时与本地推断可能不同）
    api_workdir: Option<String>,
    logs: Vec<api::LogEntry>,
    /// 关窗收尾只做一次，避免重复停核心
    shutting_down: bool,
    /// 设置窗口当前页签：0 连接与界面，1 常用录制，2 高级录制
    settings_tab: u8,
    settings: SettingsState,
    /// 等待确认的旧设置导入
    import_preview: Option<ImportPreview>,
    /// 房间列表排序：0 默认（添加顺序），1 房间号，2 状态
    sort_mode: u8,
    /// 房间列表筛选：0 全部，1 录制中，2 直播中，3 空闲
    filter: u8,
    search: String,
    show_meta: bool,
    /// 待确认删除的房间：(key, 显示名)
    pending_delete: Option<(String, String)>,
    /// 待确认「全部关闭自动录制」
    confirm_auto_off: bool,
    /// 房间设置弹窗
    room_dialog: Option<RoomDialog>,
    /// 日志级别筛选："" 表示全部
    log_level: String,
    /// 自动录制按钮的彩色图标（首帧加载后缓存）
    auto_icon: Option<egui::TextureHandle>,
    /// 内嵌播放器（同一时间只放一个房间）
    player: Option<player::Player>,
    /// 每个房间上次轮询时的总写入字节与时间，用来算真实写盘速度
    disk_seen: HashMap<String, (i64, Instant)>,
}

impl App {
    fn new() -> Self {
        let mut cfg = Self::load_settings();
        // 旧版本可能存下过 ffplay 初始化阶段的迷你窗口（162×77 之类），
        // 这种尺寸会让播放窗口小到看不见，读到就丢掉。
        cfg.player_geometry = launcher::usable_geometry(cfg.player_geometry);
        let client = ApiClient::new(cfg.base_url.clone(), None, None);
        let exe_dir = std::env::current_exe().ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let launcher = Launcher::new(cfg.base_url.clone(), api::build_auth_header(&cfg.username, &cfg.password));
        let work_dir_str = cfg.work_dir.clone();
        let th = Theme::new(theme_dark_for(&cfg.theme_mode));
        Self {
            cfg, client, launcher,
            th,
            last_theme_check: Instant::now(),
            exe_dir, work_dir_str,
            rooms: Vec::new(), series: HashMap::new(), poll_error: None,
            last_poll: Instant::now() - Duration::from_secs(10),
            status: String::new(), add_room_input: String::new(),
            show_settings: false, show_logs: false, logs: Vec::new(), api_workdir: None,
            shutting_down: false,
            settings_tab: 0, settings: SettingsState::default(),
            import_preview: None,
            sort_mode: 0, filter: 0, search: String::new(), show_meta: true,
            pending_delete: None, room_dialog: None, log_level: String::new(),
            confirm_auto_off: false,
            auto_icon: None,
            player: None,
            disk_seen: HashMap::new(),
        }
    }

    // ---------- 路径 ----------

    fn data_dir(&self) -> PathBuf { self.exe_dir.join("data") }
    fn settings_file(&self) -> PathBuf { self.data_dir().join("gui-settings.json") }
    fn core_config_file(&self) -> PathBuf { self.data_dir().join("config.json") }
    fn cli_log_file(&self) -> PathBuf { self.data_dir().join("cli.log") }
    fn gui_log_file(&self) -> PathBuf { self.data_dir().join("gui.log") }

    /// 把 GUI 自身的错误追加到 data/gui.log（写不进去也不影响运行）
    fn gui_log(&self, msg: &str) {
        use std::io::Write;
        let file = self.gui_log_file();
        let res = std::fs::create_dir_all(self.data_dir())
            .and_then(|_| OpenOptions::new().create(true).append(true).open(&file))
            .and_then(|mut f| writeln!(f, "[{}] {msg}", launcher::now_string()));
        if let Err(e) = res {
            eprintln!("写 {} 失败：{e}", file.display());
        }
    }

    /// 录制文件保存目录（相对路径按程序目录解析）
    fn work_dir(&self) -> PathBuf {
        let raw = self.cfg.work_dir.trim_matches('"').trim();
        if raw.is_empty() { return self.exe_dir.join("录播文件"); }
        let p = PathBuf::from(raw);
        if p.is_absolute() { p } else { self.exe_dir.join(p) }
    }

    fn load_settings() -> Config {
        let exe_dir = std::env::current_exe().ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let file = exe_dir.join("data").join("gui-settings.json");
        std::fs::read_to_string(file)
            .ok()
            .and_then(|s| serde_json::from_str::<Config>(&s).ok())
            .unwrap_or_default()
    }

    fn save_settings(&self) -> Result<(), String> {
        let dir = self.data_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}：{e}", dir.display()))?;
        let mut cfg = self.cfg.clone();
        cfg.work_dir = self.work_dir_str.trim_matches('"').trim().to_string();
        let json = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
        std::fs::write(self.settings_file(), json).map_err(|e| format!("{}：{e}", self.settings_file().display()))
    }

    // ---------- 导入旧设置 ----------

    /// 选中文件后先解析一遍，认出是核心配置还是界面设置，只做预览不落盘
    fn begin_import(&mut self, path: PathBuf) {
        self.import_preview = None;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                self.status = format!("读取 {} 失败：{e}", path.display());
                return;
            }
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                self.status = format!("{} 不是合法的 JSON：{e}", path.file_name().unwrap_or_default().to_string_lossy());
                return;
            }
        };

        let kind = if value.get("Global").is_some() || value.get("Rooms").is_some()
            || value.get("global").is_some() || value.get("rooms").is_some()
        {
            ImportKind::Core
        } else if value.get("baseUrl").is_some() || value.get("themeMode").is_some()
            || value.get("pollMs").is_some() || value.get("minimizeOnClose").is_some()
        {
            ImportKind::Gui
        } else {
            self.status = "这个文件既不像核心的 config.json，也不像界面的 gui-settings.json".into();
            return;
        };

        let summary = match kind {
            ImportKind::Core => {
                let rooms = value
                    .get("Rooms")
                    .or_else(|| value.get("rooms"))
                    .and_then(|r| r.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let globals = value
                    .get("Global")
                    .or_else(|| value.get("global"))
                    .and_then(|g| g.as_object())
                    .map(|o| o.len())
                    .unwrap_or(0);
                format!("核心配置：{rooms} 个房间、{globals} 项全局设置；导入后会覆盖 data\\config.json 并重启录制核心")
            }
            ImportKind::Gui => {
                let keys = value.as_object().map(|o| o.len()).unwrap_or(0);
                format!("界面设置：{keys} 项（连接、配色、播放器、保存目录等）；导入后立即生效")
            }
        };

        let file_name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        self.import_preview = Some(ImportPreview {
            path,
            file_name,
            kind,
            summary,
            restart_core: true,
        });
    }

    /// 真正执行导入：先备份现有文件，再覆盖，必要时重启核心。
    /// `rooms_only` 只对核心配置有意义：只把房间合并进来，保留现有的全局设置。
    fn apply_import(&mut self, rooms_only: bool) {
        let Some(p) = self.import_preview.take() else { return };
        let data_dir = self.data_dir();
        if let Err(e) = std::fs::create_dir_all(&data_dir) {
            self.status = format!("创建 {} 失败：{e}", data_dir.display());
            return;
        }

        if p.kind == ImportKind::Core && rooms_only {
            let target = self.core_config_file();
            let (added, skipped, backup) = match import_core_rooms(&p.path, &target) {
                Ok(v) => v,
                Err(e) => {
                    self.status = format!("导入失败：{e}");
                    return;
                }
            };
            if added == 0 {
                self.status = format!("没有新房间可导入（{skipped} 个已存在或无法识别）");
                return;
            }
            let backup_note = backup
                .as_ref()
                .and_then(|b| b.file_name().map(|n| n.to_string_lossy().to_string()))
                .map(|n| format!("，原文件已备份为 {n}"))
                .unwrap_or_default();
            let running = self.launcher.pid().is_some();
            if running && p.restart_core {
                self.launcher.stop();
                self.launcher.reset();
            }
            self.last_poll = Instant::now() - Duration::from_secs(10);
            self.status = format!(
                "已从 {} 导入 {added} 个房间（跳过 {skipped} 个）{}{}",
                p.file_name,
                backup_note,
                if running { "，录制核心正在重启…" } else { "" }
            );
            return;
        }

        match p.kind {
            ImportKind::Core => {
                let target = self.core_config_file();
                let backup = match import_core_config(&p.path, &target) {
                    Ok(b) => b,
                    Err(e) => {
                        self.status = format!("导入失败：{e}");
                        return;
                    }
                };
                let backup_note = backup
                    .as_ref()
                    .and_then(|b| b.file_name().map(|n| n.to_string_lossy().to_string()))
                    .map(|n| format!("，原文件已备份为 {n}"))
                    .unwrap_or_default();
                let running = self.launcher.pid().is_some();
                if running && p.restart_core {
                    self.launcher.stop();
                    self.launcher.reset();
                }
                self.settings = SettingsState::default();
                self.last_poll = Instant::now() - Duration::from_secs(10);
                self.status = format!(
                    "已导入 {}：{}{}{}",
                    p.file_name,
                    p.summary,
                    backup_note,
                    if running { "，录制核心正在重启…" } else { "" }
                );
            }
            ImportKind::Gui => {
                let text = match std::fs::read_to_string(&p.path) {
                    Ok(t) => t,
                    Err(e) => {
                        self.status = format!("读取失败：{e}");
                        return;
                    }
                };
                let imported: Config = match serde_json::from_str(&text) {
                    Ok(c) => c,
                    Err(e) => {
                        self.status = format!("解析界面设置失败：{e}");
                        return;
                    }
                };
                let old_wd = self.cfg.work_dir.clone();
                let old_url = self.cfg.base_url.clone();
                self.cfg = imported;
                self.work_dir_str = self.cfg.work_dir.clone();
                self.th = Theme::new(theme_dark_for(&self.cfg.theme_mode));
                self.last_theme_check = Instant::now();
                match self.save_settings() {
                    Ok(()) => self.status = format!("已导入界面设置：{}", p.summary),
                    Err(e) => self.status = format!("导入后保存失败：{e}"),
                }
                if old_url != self.cfg.base_url {
                    self.reconnect();
                }
                if old_wd != self.cfg.work_dir && self.launcher.pid().is_some() {
                    self.launcher.stop();
                    self.launcher.reset();
                }
            }
        }
    }

    /// 切换配色模式（system / light / dark）：立即生效、立即写盘，手动选定后不再被系统覆盖
    fn set_theme_mode(&mut self, mode: &str, ctx: &egui::Context) {
        self.cfg.theme_mode = mode.to_string();
        self.th = Theme::new(theme_dark_for(mode));
        self.last_theme_check = Instant::now();
        apply_style(ctx, &self.th);
        if let Err(e) = self.save_settings() {
            self.gui_log(&format!("保存配色设置失败：{e}"));
        }
        self.status = match mode {
            "light" => "配色已固定为浅色（点左侧刷新图标可改回跟随系统）".into(),
            "dark" => "配色已固定为深色（点左侧刷新图标可改回跟随系统）".into(),
            _ => format!("配色跟随系统（当前{}）", self.th.label()),
        };
    }

    fn bootstrap(&mut self) {
        let cfg_port = port_of(&self.cfg.base_url).unwrap_or(DEFAULT_PORT);
        let cli = launcher::find_cli(&self.exe_dir);
        let config_file = self.core_config_file();
        let work_dir = self.work_dir();
        let log_file = self.cli_log_file();
        match self.launcher.bootstrap(
            self.cfg.auto_launch, cli, cfg_port, &config_file, &work_dir, &log_file,
        ) {
            Ok(port) if port != 0 && port != cfg_port => {
                // 端口被占用，录制核心换了端口
                self.cfg.base_url = format!("http://localhost:{port}");
                self.reconnect();
            }
            Ok(_) => {}
            Err(e) => self.status = e,
        }
    }

    fn reconnect(&mut self) {
        let u = if self.cfg.username.is_empty() { None } else { Some(self.cfg.username.clone()) };
        let p = if self.cfg.password.is_empty() { None } else { Some(self.cfg.password.clone()) };
        self.client = ApiClient::new(self.cfg.base_url.clone(), u, p);
        let auth = api::build_auth_header(&self.cfg.username, &self.cfg.password);
        self.launcher.set_endpoint(&self.cfg.base_url, auth);
        self.status = "已重连".into();
        self.last_poll = Instant::now() - Duration::from_secs(10);
        // 换了核心，之前读到的设置作废
        self.settings = SettingsState::default();
    }

    // ---------- 录制设置 ----------

    fn load_recording_settings(&mut self) {
        let cfg = match self.client.get_global_config() {
            Ok(v) => v,
            Err(e) => {
                self.settings.error = Some(format!("读取录制设置失败：{e}"));
                self.settings.loaded = false;
                return;
            }
        };
        let defaults = self.client.get_default_config().unwrap_or(Value::Null);

        let mut fields = std::collections::HashMap::new();
        let mut default_map = std::collections::HashMap::new();
        for f in config::FIELDS {
            let (enabled, value) = config::read_field(&cfg, f);
            let default = config::read_default(&defaults, f);
            // 没覆盖时直接拿默认值做初始值：既用于展示，用户勾上「覆盖」后也从默认值开始改
            let value = if enabled && !value.is_null() { value } else { default.clone() };
            fields.insert(f.key, FieldState { enabled, value });
            default_map.insert(f.default_key, default);
        }
        self.settings.fields = fields;
        self.settings.defaults = default_map;
        self.settings.loaded = true;
        self.settings.error = None;
        self.settings.note = None;
    }

    fn save_recording_settings(&mut self) {
        let mut items = Vec::new();
        for f in config::FIELDS {
            if let Some(st) = self.settings.fields.get(f.key) {
                items.push((f.key.to_string(), st.enabled, st.value.clone()));
            }
        }
        if items.is_empty() {
            self.settings.note = Some("还没有读到设置，先点「重新读取」".into());
            return;
        }
        let body = config::build_patch(&items);
        match self.client.set_global_config(&body) {
            Ok(_) => {
                self.load_recording_settings();
                self.settings.note = Some("已保存，录制核心立即生效".into());
                self.last_poll = Instant::now() - Duration::from_secs(10);
            }
            Err(e) => self.settings.note = Some(format!("保存失败：{e}")),
        }
    }

    // ---------- 房间设置 ----------

    fn open_room_settings(&mut self, room: &Room) {
        self.room_dialog = Some(RoomDialog {
            key: room.key(),
            room_id: room.room_id,
            name: room.display_name().to_string(),
            auto_record: room.auto_record,
            fields: std::collections::HashMap::new(),
            defaults: std::collections::HashMap::new(),
            loaded: false,
            error: None,
            note: None,
        });
        self.load_room_settings();
    }

    fn load_room_settings(&mut self) {
        let Some(room_id) = self.room_dialog.as_ref().map(|d| d.room_id) else { return };
        let cfg = self.client.get_room_config(room_id);
        let global = self.client.get_global_config().unwrap_or(Value::Null);
        let defaults_raw = self.client.get_default_config().unwrap_or(Value::Null);

        let Some(dialog) = self.room_dialog.as_mut() else { return };
        let cfg = match cfg {
            Ok(v) => v,
            Err(e) => {
                dialog.error = Some(format!("读取房间设置失败：{e}"));
                dialog.loaded = false;
                return;
            }
        };

        let mut fields = HashMap::new();
        let mut defaults = HashMap::new();
        for field in config::room_fields() {
            let (enabled, value) = config::read_field(&cfg, field);
            let inherited = config::effective_global(&global, &defaults_raw, field);
            let value = if enabled && !value.is_null() { value } else { inherited.clone() };
            fields.insert(field.key, FieldState { enabled, value });
            defaults.insert(field.key, inherited);
        }
        dialog.auto_record = cfg
            .get("autoRecord")
            .and_then(Value::as_bool)
            .unwrap_or(dialog.auto_record);
        dialog.fields = fields;
        dialog.defaults = defaults;
        dialog.loaded = true;
        dialog.error = None;
    }

    fn save_room_settings(&mut self) {
        let Some(dialog) = self.room_dialog.as_ref() else { return };
        let mut items = Vec::new();
        for field in config::room_fields() {
            if let Some(state) = dialog.fields.get(field.key) {
                items.push((field.key.to_string(), state.enabled, state.value.clone()));
            }
        }
        if items.is_empty() {
            if let Some(dialog) = self.room_dialog.as_mut() {
                dialog.note = Some("还没读到设置".into());
            }
            return;
        }
        let mut body = config::build_patch(&items);
        if let Value::Object(map) = &mut body {
            map.insert("autoRecord".to_string(), Value::Bool(dialog.auto_record));
        }
        let room_id = dialog.room_id;
        match self.client.set_room_config(room_id, &body) {
            Ok(_) => {
                self.load_room_settings();
                if let Some(dialog) = self.room_dialog.as_mut() {
                    dialog.note = Some("已保存，立即生效".into());
                }
                self.last_poll = Instant::now() - Duration::from_secs(10);
            }
            Err(e) => {
                if let Some(dialog) = self.room_dialog.as_mut() {
                    dialog.note = Some(format!("保存失败：{e}"));
                }
            }
        }
    }

    // ---------- 房间列表 ----------

    /// 从「纯数字 / 直播间链接 / 带 room_id 参数的链接」里取出房间号
    fn parse_room_input(raw: &str) -> Result<i64, String> {
        let s = raw.trim();
        if s.is_empty() {
            return Err("请输入房间号或直播间链接".into());
        }
        if let Ok(v) = s.parse::<i64>() {
            if v > 0 {
                return Ok(v);
            }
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
                    if !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()) {
                        if let Ok(v) = seg.parse::<i64>() {
                            if v > 0 {
                                return Ok(v);
                            }
                        }
                    }
                }
                // 再看 ?room_id=12345 这类参数
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(v) = digits.parse::<i64>() {
                    if v > 0 {
                        return Ok(v);
                    }
                }
            }
        }
        Err("没认出房间号：支持纯数字、https://live.bilibili.com/12345 这类链接".into())
    }

    /// 探一下房间是否真实存在（走 B 站公开接口，不需要登录，也不依赖录制核心）
    fn probe_room(id: i64) -> RoomProbe {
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
            .and_then(|v| v.pointer("/data/info/uname").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();

        RoomProbe::Valid { room_id: real, uname, live }
    }

    /// 校验 → 去重 → 调核心添加，结果写进状态栏
    fn try_add_room(&mut self) -> Result<(), String> {
        let id = Self::parse_room_input(&self.add_room_input)?;
        let mut real = id;
        let mut note = String::new();
        match Self::probe_room(id) {
            RoomProbe::Invalid(msg) => return Err(msg),
            RoomProbe::Valid { room_id, uname, live } => {
                real = room_id;
                if !uname.is_empty() {
                    note = format!("，主播 {uname}{}", if live == 0 { "（未开播）" } else { "" });
                }
                if real != id {
                    note.push_str(&format!("，短号 {id} 对应 {real}"));
                }
            }
            RoomProbe::Unknown(e) => note = format!("，未能校验（{e}）"),
        }
        if self.rooms.iter().any(|r| r.room_id == real || r.room_id == id) {
            return Err(format!("房间 {real} 已经在列表里了"));
        }
        self.client
            .add_room(id, true)
            .map_err(|e| format!("添加失败：{e}"))?;
        self.status = format!("已添加房间 {real}{note}");
        self.add_room_input.clear();
        Ok(())
    }

    fn visible_rooms(&self) -> Vec<Room> {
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
            2 => list.sort_by_key(|r| (if r.recording { 0 } else if r.streaming { 1 } else { 2 }, r.room_id)),
            _ => {}
        }
        list
    }

    fn batch(&mut self, action: &str) {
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
                    if room.recording { Ok(()) } else { self.client.start(&key) }
                }
                "stop_all" => {
                    if room.recording { self.client.stop(&key) } else { Ok(()) }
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

    fn poll(&mut self) {
        match self.client.get_rooms() {
            Ok(rooms) => {
                if self.poll_error.is_some() { self.poll_error = None; }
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
                    let rate = self.disk_seen.get(&key).and_then(|(pb, pt)| {
                        let dt = now.duration_since(*pt).as_secs_f64();
                        if bytes >= *pb && dt > 0.3 {
                            Some((bytes - *pb) as f64 / dt / 1048576.0)
                        } else {
                            None
                        }
                    // 还没攒到两轮样本时用网络码率顶上，比核心的毫秒级瞬时值靠谱
                    }).unwrap_or(r.io_stats.network_mbps);
                    rates.insert(key.clone(), rate);
                    if r.recording { seen_now.push((key, bytes)); }
                }
                for r in &mut self.rooms {
                    if r.recording {
                        if let Some(v) = rates.get(&r.key()) { r.io_stats.disk_mbps = *v; }
                    } else {
                        r.io_stats.disk_mbps = 0.0;
                    }
                }
                for r in &self.rooms {
                    let key = r.key();
                    let rate = rates.get(&key).copied().unwrap_or(0.0);
                    let s = self.series.entry(key).or_insert_with(|| Series::new(self.cfg.max_points));
                    if r.recording {
                        s.push(Sample {
                            time: now_secs(),
                            mbps: r.io_stats.network_mbps,
                            disk_mbps: rate,
                        });
                    } else {
                        s.clear();
                    }
                }
                for (k, b) in seen_now {
                    self.disk_seen.insert(k, (b, now));
                }
                let keys: Vec<String> = self.series.keys().cloned().collect();
                for k in keys {
                    if !self.rooms.iter().any(|r| r.key() == k) { self.series.remove(&k); }
                }
                // 调试用：设了 RS_AUTO_PLAY 就自动打开第一个在录房间的播放窗口，
                // 方便无人值守地验证播放窗口布局，正常启动不受影响。
                if self.player.is_none() && std::env::var_os("RS_AUTO_PLAY").is_some() {
                    if let Some(r) = self.rooms.iter().find(|r| r.recording).cloned() {
                        self.play_current(&r);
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
                    self.gui_log(&format!("录制核心工作目录：{}", self.api_workdir.as_deref().unwrap_or("")));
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
        if self.show_logs {
            if let Ok(logs) = self.client.fetch_logs() { self.logs = logs; }
        }
    }

    fn act(&mut self, key: &str, action: &str) {
        let result = match action {
            "start" => self.client.start(key),
            "stop" => self.client.stop(key),
            "split" => self.client.split(key),
            "refresh" => self.client.refresh(key),
            "delete" => self.client.delete(key),
            _ => Ok(()),
        };
        let label = match action {
            "start" => "开始录制", "stop" => "停止录制", "split" => "切片",
            "refresh" => "刷新", "delete" => "删除房间", _ => action,
        };
        self.status = match result {
            Ok(()) => format!("{label}成功"),
            Err(e) => format!("{label}失败：{e}"),
        };
        self.last_poll = Instant::now() - Duration::from_secs(10);
    }


    /// 打开内嵌播放器。播放列表、解码、切片衔接都在 player 模块里，
    /// 这里只负责确定保存目录和起播文件。
    fn play_current(&mut self, room: &Room) {
        // 每次点播放前刷新一次真实工作目录（本地缓存失效也无妨，localhost 调用很快）
        if let Ok(wd) = self.client.get_workdir() {
            if !wd.trim().is_empty() { self.api_workdir = Some(wd); }
        }
        let Some(ffmpeg) = player::find_ffmpeg(&self.exe_dir, &self.cfg.player_path) else {
            self.status = "没有找到 ffmpeg.exe：放到程序目录，或在「设置 → 播放」里指向 ffmpeg 所在目录".into();
            return;
        };
        let start = self.find_recording_file(room);
        let title = room.display_name().to_string();
        let ids = vec![room.room_id.to_string(), room.short_id.to_string()];
        self.player = Some(player::Player::start(ffmpeg, self.record_root(), ids, title.clone(), start));
        self.status = format!("内嵌播放：{title}（切片处自动接上）");
    }

    /// 实际录制目录：核心报告的工作目录优先，其次界面设置里的保存目录
    pub(crate) fn record_root(&self) -> PathBuf {
        self.api_workdir.as_deref()
            .map(|s| s.trim_matches('"').trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| self.work_dir())
    }

    /// 播放器解析顺序：设置里填的路径 → 程序同目录的 ffplay.exe → 系统默认关联。
    /// 内嵌播放上线后前端不再调用它，保留给外部播放器回退用。
    #[allow(dead_code)]
    fn resolve_player(&self) -> launcher::PlayerChoice {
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

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = Instant::now();

        // 关窗前收尾：停掉录制（让 FLV 正常写完）并结束自己拉起的录制核心。
        // eframe 在部分平台是直接 exit(0) 退出，不会走 Drop，所以必须在这里做，
        // 否则每次关窗都会留下一个没有界面的核心进程继续跑。
        if !self.shutting_down && ctx.input(|i| i.viewport().close_requested()) {
            if self.cfg.minimize_on_close {
                // 只收窗不收工：录制核心继续跑，任务栏点回来就能看到
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                self.status = "已最小化到任务栏，录制继续".into();
            } else {
                self.shutting_down = true;
                self.gui_log("窗口关闭：停止录制核心并保存设置");
                self.launcher.stop();
                if let Err(e) = self.save_settings() {
                    self.gui_log(&format!("关闭时保存设置失败：{e}"));
                }
            }
        }
        // 已经在收尾了，不再拉取房间列表、不再画界面
        if self.shutting_down {
            return;
        }

        // 首帧把自动录制按钮的彩色图标注册成纹理
        if self.auto_icon.is_none() {
            self.auto_icon = load_auto_icon(ctx);
        }

        // 第一次打开录制设置页时读一遍核心配置
        if self.show_settings
            && self.settings_tab > 0
            && !self.settings.loaded
            && self.settings.error.is_none()
        {
            self.load_recording_settings();
        }

        // 只有「跟随系统」时才每 5 秒检查系统主题；手动选过深色/浅色就不再被覆盖
        if follows_system(&self.cfg.theme_mode)
            && self.last_theme_check.elapsed() > Duration::from_secs(5)
        {
            self.last_theme_check = now;
            let sys_dark = read_system_dark();
            if sys_dark != self.th.dark {
                self.th = Theme::new(sys_dark);
                apply_style(ctx, &self.th);
            }
        }

        // 录制核心：首次检查 → 自动拉起 → 等待就绪
        if self.launcher.state == launcher::CoreState::Pending { self.bootstrap(); }
        self.launcher.tick();

        let dt = now.duration_since(self.last_poll).as_millis() as u64;
        if dt >= self.cfg.poll_ms {
            self.last_poll = now;
            self.poll();
        }

        let (core_text, core_color) = match self.launcher.state {
            launcher::CoreState::Ready => (self.launcher.state_text(), self.th.ok),
            launcher::CoreState::Starting | launcher::CoreState::Pending => (self.launcher.state_text(), self.th.warn),
            _ => (self.launcher.state_text(), self.th.bad),
        };
        let status = self.status.clone();
        let rooms_len = self.rooms.len();

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.set_height(30.0);
                ui.add(egui::Label::new(
                    egui::RichText::new("录播姬").size(18.0).strong().color(self.th.text),
                ));
                ui.separator();
                ui.colored_label(core_color, &core_text);
                if rooms_len > 0 { ui.label(format!("{rooms_len} 个房间")); }
                if !status.is_empty() {
                    ui.separator();
                    ui.label(weak_text(&self.th, &status));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("退出").on_hover_text("停止录制并退出程序").clicked() {
                        self.shutting_down = true;
                        self.gui_log("用户点击退出：停止录制核心并保存设置");
                        self.launcher.stop();
                        if let Err(e) = self.save_settings() {
                            self.gui_log(&format!("退出时保存设置失败：{e}"));
                        }
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if ui.button("设置").clicked() { self.show_settings ^= true; }
                    if ui.button("日志").clicked() {
                        self.show_logs ^= true;
                        if self.show_logs {
                            if let Ok(logs) = self.client.fetch_logs() { self.logs = logs; }
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        let (is_auto, is_light, is_dark) = (
                            self.cfg.theme_mode == "system",
                            self.cfg.theme_mode == "light",
                            self.cfg.theme_mode == "dark",
                        );
                        if ui.selectable_label(is_auto, "🔄")
                            .on_hover_text("跟随系统：系统换深浅色，界面跟着换")
                            .clicked()
                        {
                            self.set_theme_mode("system", ctx);
                        }
                        if ui.selectable_label(is_light, "☀")
                            .on_hover_text("固定浅色（不再跟随系统）")
                            .clicked()
                        {
                            self.set_theme_mode("light", ctx);
                        }
                        if ui.selectable_label(is_dark, "🌙")
                            .on_hover_text("固定深色（不再跟随系统）")
                            .clicked()
                        {
                            self.set_theme_mode("dark", ctx);
                        }
                    });
                });
            });
        });

        if self.show_settings { self.render_settings(ctx); }
        if self.show_logs { self.render_logs(ctx); }
        if let Some(p) = &mut self.player {
            p.tick(ctx);
            if !p.ui(ctx) {
                p.stop();
                self.player = None;
            }
        }
        if self.room_dialog.is_some() { self.render_room_dialog(ctx); }
        self.render_confirm_dialogs(ctx);

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
            ui.horizontal(|ui| {
                ui.set_height(26.0);
                ui.label("添加房间:");
                let input = ui.add_sized(
                    egui::vec2(210.0, 26.0),
                    egui::TextEdit::singleline(&mut self.add_room_input)
                        .hint_text("房间号或直播间链接"),
                );
                let submitted = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("添加").clicked() || submitted {
                    if let Err(e) = self.try_add_room() {
                        self.status = e;
                    }
                    self.last_poll = Instant::now() - Duration::from_secs(10);
                }

                ui.separator();
                ui.label("搜索");
                ui.add_sized(
                    egui::vec2(170.0, 26.0),
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("标题 / 主播 / 房间号"),
                );
                egui::ComboBox::from_id_salt("sort_mode")
                    .selected_text(match self.sort_mode { 1 => "按房间号", 2 => "按状态", _ => "默认顺序" })
                    .width(96.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.sort_mode, 0, "默认顺序");
                        ui.selectable_value(&mut self.sort_mode, 1, "按房间号");
                        ui.selectable_value(&mut self.sort_mode, 2, "按状态");
                    });
                egui::ComboBox::from_id_salt("filter_mode")
                    .selected_text(match self.filter { 1 => "录制中", 2 => "直播中", 3 => "空闲", _ => "全部" })
                    .width(80.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.filter, 0, "全部");
                        ui.selectable_value(&mut self.filter, 1, "录制中");
                        ui.selectable_value(&mut self.filter, 2, "直播中");
                        ui.selectable_value(&mut self.filter, 3, "空闲");
                    });
                ui.checkbox(&mut self.show_meta, "显示标题");
            });
            ui.horizontal(|ui| {
                ui.set_height(26.0);
                if ui.small_button("刷新全部").clicked() { self.batch("refresh_all"); }
                if ui.small_button("全部开始").clicked() { self.batch("start_all"); }
                if ui.small_button("全部停止").clicked() { self.batch("stop_all"); }
                if ui.small_button("自动录制全开").clicked() { self.batch("auto_on"); }
                if ui.small_button("自动录制全关").clicked() { self.confirm_auto_off = true; }
                let shown = self.visible_rooms().len();
                ui.label(weak_text(&self.th, &format!("显示 {shown} / 共 {}", self.rooms.len())));
            });
            ui.separator();

            egui::ScrollArea::vertical().show(ui, |ui| {
                let rooms = self.visible_rooms();
                // 自适应网格：按可用宽度决定列数（每格最小 360px，最多 4 列）。
                // 逐行用 horizontal 排布，不用 egui::Grid——Grid 在这个场景下会把首行
                // 让出来当空行，导致工具栏和第一行卡片之间空出一整行高度。
                let avail = ui.available_width();
                let gap = 10.0;
                let min_card = 360.0;
                let cols = ((avail / min_card).floor() as usize).clamp(1, 4);
                let col_w = ((avail - gap * (cols as f32 - 1.0)) / cols as f32).max(240.0);
                for (row_i, chunk) in rooms.chunks(cols).enumerate() {
                    if row_i > 0 {
                        ui.add_space(6.0);
                    }
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for room in chunk {
                            ui.allocate_ui_with_layout(
                                egui::vec2(col_w, 0.0),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    // 内容最小宽度不许超过格子宽度，否则整列被撑爆、卡片溢出屏幕
                                    ui.set_min_width(col_w);
                                    ui.set_max_width(col_w);
                                    self.render_room_card(ui, room);
                                },
                            );
                        }
                    });
                }
                if rooms.is_empty() {
                    if !self.rooms.is_empty() {
                        ui.add_space(12.0);
                        ui.label(weak_text(&self.th, "没有符合搜索/筛选条件的房间。"));
                    } else {
                        self.render_empty_hint(ui);
                    }
                }
            });
        });

        // 有房间在录制就按 ~60fps 连续刷新：X 轴随时间滑动，折线才是顺的；
        // 全空闲时降到 4fps，别白烧 CPU
        let any_rec = self.rooms.iter().any(|r| r.recording);
        ctx.request_repaint_after(if any_rec {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(250)
        });
    }
}




impl App {



}

const TEMPLATE_FIELD: &str = "optionalFileNameRecordTemplate";


impl Drop for App {
    fn drop(&mut self) {
        let _ = self.save_settings();
    }
}

fn port_of(url: &str) -> Option<u16> {
    url.rsplit(':').next()?.trim_end_matches('/').parse::<u16>().ok()
}


/// 窗口图标：把打包进 exe 的 256 图标交给窗口系统，任务栏/Alt-Tab 才显示自己的图标。
fn load_window_icon() -> egui::IconData {
    const BYTES: &[u8] = include_bytes!("../assets/app_256.png");
    match image::load_from_memory(BYTES) {
        Ok(img) => {
            let rgba = img.to_rgba8();
            let (width, height) = rgba.dimensions();
            egui::IconData { rgba: rgba.into_raw(), width, height }
        }
        // 读失败也不能让程序起不来，退化成 1x1 透明图标
        Err(_) => egui::IconData { rgba: vec![0, 0, 0, 0], width: 1, height: 1 },
    }
}

/// 初始窗口尺寸（逻辑像素）。
/// 固定写 1100×720 在 150% 缩放下物理尺寸是 1650×1080，1080p 屏幕会直接铺满，
/// 所以按「屏幕工作区 × 85%」算，再用系统 DPI 换算回逻辑像素。
#[cfg(windows)]
fn initial_inner_size() -> [f32; 2] {
    use winapi::shared::windef::RECT;
    use winapi::um::wingdi::{GetDeviceCaps, LOGPIXELSX};
    use winapi::um::winuser::{GetDC, ReleaseDC, SystemParametersInfoW, SPI_GETWORKAREA};
    unsafe {
        let dpi = {
            let hdc = GetDC(std::ptr::null_mut());
            if hdc.is_null() {
                96
            } else {
                let d = GetDeviceCaps(hdc, LOGPIXELSX as i32);
                ReleaseDC(std::ptr::null_mut(), hdc);
                if d > 0 { d } else { 96 }
            }
        };
        let scale = (dpi as f32 / 96.0).clamp(1.0, 4.0);
        let mut r: RECT = std::mem::zeroed();
        let ok = SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut _ as *mut _, 0);
        if ok == 0 { return [1100.0, 720.0]; }
        let (pw, ph) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
        let w = (pw / scale * 0.85).clamp(880.0, 1280.0);
        let h = (ph / scale * 0.85).clamp(540.0, 900.0);
        [w, h]
    }
}

#[cfg(not(windows))]
fn initial_inner_size() -> [f32; 2] { [1100.0, 720.0] }

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("RS录播姬");
        println!("  --minimized       启动后最小化到任务栏（录制核心照常在后台运行）");
        println!("  --dump-settings   读取当前核心的录制设置并回写一遍（排错用，不开窗口）");
        println!("  --dump-room <号>  读取/回写某个房间的设置（排错用）");
        println!("  --api <地址>      配合 --dump-settings 指定核心地址");
        println!("  --import-config <文件>  把旧的 config.json 复制到 data 目录（先备份现有的），然后退出");
        println!("环境变量：BLR_CLI_PATH 指定录制核心 CLI 的路径（默认在程序同目录的 cli 文件夹里找）");
        return Ok(());
    }

    // 排错/迁移用：把旧的 config.json 导入到程序目录的 data 下
    if args.iter().any(|a| a == "--import-config") {
        let i = args.iter().position(|a| a == "--import-config").unwrap();
        let Some(path) = args.get(i + 1) else {
            eprintln!("用法：RS录播姬.exe --import-config <旧的 config.json>");
            std::process::exit(2);
        };
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let target = exe_dir.join("data").join("config.json");
        match import_core_config(Path::new(path), &target) {
            Ok(Some(b)) => println!("已导入 {path} -> {}\n原配置备份在 {}", target.display(), b.display()),
            Ok(None) => println!("已导入 {path} -> {}（之前没有配置，无需备份）", target.display()),
            Err(e) => {
                eprintln!("导入失败：{e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    // 排错用：不开界面，验证「读设置 -> 打包 -> 回写」这条链路
    if args.iter().any(|a| a == "--dump-settings") {
        let mut cfg = App::load_settings();
        if let Some(i) = args.iter().position(|a| a == "--api") {
            if let Some(url) = args.get(i + 1) {
                cfg.base_url = url.clone();
            }
        }
        let user = if cfg.username.is_empty() { None } else { Some(cfg.username.clone()) };
        let pass = if cfg.password.is_empty() { None } else { Some(cfg.password.clone()) };
        let client = ApiClient::new(cfg.base_url.clone(), user, pass);
        let global = match client.get_global_config() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("读取 {} 的设置失败：{e}", cfg.base_url);
                std::process::exit(1);
            }
        };
        let defaults = client.get_default_config().unwrap_or(Value::Null);
        let mut items = Vec::new();
        for field in config::FIELDS {
            let (enabled, value) = config::read_field(&global, field);
            let default = config::read_default(&defaults, field);
            let shown = if enabled && !value.is_null() { value } else { default.clone() };
            println!(
                "{}\t覆盖={}\t值={}\t默认={}",
                field.key, enabled, shown, default
            );
            items.push((field.key.to_string(), enabled, shown));
        }
        let patch = config::build_patch(&items);
        println!("PATCH={patch}");

        let template = items
            .iter()
            .find(|(key, _, _)| key == TEMPLATE_FIELD)
            .map(|(_, _, value)| value.as_str().unwrap_or_default().to_string())
            .unwrap_or_default();
        match client.generate_file_name(&template) {
            Ok(check) => println!("模板测试：ok={} 路径={}", check.ok, check.relative),
            Err(e) => println!("模板测试失败：{e}"),
        }

        match client.set_global_config(&patch) {
            Ok(_) => println!("回写成功"),
            Err(e) => println!("回写失败：{e}"),
        }
        return Ok(());
    }

    // 排错用：不开界面，单独跑一次「添加房间」前的有效性校验
    if let Some(i) = args.iter().position(|a| a == "--probe-room") {
        let Some(id) = args.get(i + 1).and_then(|s| s.parse::<i64>().ok()) else {
            eprintln!("用法：--probe-room <房间号>");
            std::process::exit(2);
        };
        match App::probe_room(id) {
            RoomProbe::Valid { room_id, uname, live } => println!(
                "有效：输入 {id} → 房间 {room_id}，主播 {}，{}",
                if uname.is_empty() { "(未取到)" } else { uname.as_str() },
                if live == 0 { "未开播" } else { "直播中" }
            ),
            RoomProbe::Invalid(msg) => println!("无效：{msg}"),
            RoomProbe::Unknown(msg) => println!("无法校验：{msg}"),
        }
        return Ok(());
    }

    // 排错用：不开界面，按保存目录找这个房间现在该播的文件
    if let Some(i) = args.iter().position(|a| a == "--find-recording") {
        let Some(room_id) = args.get(i + 1).and_then(|s| s.parse::<i64>().ok()) else {
            eprintln!("用法：--find-recording <房间号> [--dir <保存目录>]");
            std::process::exit(2);
        };
        let dir = match args.iter().position(|a| a == "--dir").and_then(|j| args.get(j + 1)) {
            Some(d) => PathBuf::from(d),
            None => {
                let c = App::load_settings();
                if c.work_dir.trim().is_empty() { PathBuf::from(".") } else { PathBuf::from(c.work_dir.trim()) }
            }
        };
        let ids = [room_id.to_string()];
        match App::find_recording_in(&dir, &ids) {
            Some(p) => {
                let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                println!("找到：{}（{} B）", p.display(), len);
            }
            None => println!("没找到：{} 下没有房间 {room_id} 的有内容 flv", dir.display()),
        }
        return Ok(());
    }

    // 排错用：验证单个房间设置的「读 -> 打包 -> 回写」
    if let Some(i) = args.iter().position(|a| a == "--dump-room") {
        let Some(room_id) = args.get(i + 1).and_then(|s| s.parse::<i64>().ok()) else {
            eprintln!("用法：--dump-room <房间号> [--api <地址>]");
            std::process::exit(2);
        };
        let mut cfg = App::load_settings();
        if let Some(j) = args.iter().position(|a| a == "--api") {
            if let Some(url) = args.get(j + 1) {
                cfg.base_url = url.clone();
            }
        }
        let user = if cfg.username.is_empty() { None } else { Some(cfg.username.clone()) };
        let pass = if cfg.password.is_empty() { None } else { Some(cfg.password.clone()) };
        let client = ApiClient::new(cfg.base_url.clone(), user, pass);
        let room_cfg = match client.get_room_config(room_id) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("读取房间 {room_id} 的设置失败：{e}");
                std::process::exit(1);
            }
        };
        let global = client.get_global_config().unwrap_or(Value::Null);
        let defaults = client.get_default_config().unwrap_or(Value::Null);
        let mut items = Vec::new();
        for field in config::room_fields() {
            let (enabled, value) = config::read_field(&room_cfg, field);
            let inherited = config::effective_global(&global, &defaults, field);
            let shown = if enabled && !value.is_null() { value } else { inherited.clone() };
            println!("{}\t覆盖={}\t值={}\t全局={}", field.key, enabled, shown, inherited);
            items.push((field.key.to_string(), enabled, shown));
        }
        let mut body = config::build_patch(&items);
        if let Value::Object(map) = &mut body {
            map.insert(
                "autoRecord".to_string(),
                Value::Bool(room_cfg.get("autoRecord").and_then(Value::as_bool).unwrap_or(true)),
            );
        }
        println!("PATCH={body}");
        match client.set_room_config(room_id, &body) {
            Ok(_) => println!("回写成功"),
            Err(e) => println!("回写失败：{e}"),
        }
        return Ok(());
    }

    // 排错用：不开界面，走一遍「添加房间」的请求
    if let Some(i) = args.iter().position(|a| a == "--add-room") {
        let Some(room_id) = args.get(i + 1).and_then(|s| s.parse::<i64>().ok()) else {
            eprintln!("用法：--add-room <房间号> [--api <地址>]");
            std::process::exit(2);
        };
        let mut cfg = App::load_settings();
        if let Some(j) = args.iter().position(|a| a == "--api") {
            if let Some(url) = args.get(j + 1) {
                cfg.base_url = url.clone();
            }
        }
        let client = ApiClient::new(cfg.base_url.clone(), None, None);
        match client.add_room(room_id, true) {
            Ok(()) => println!("添加成功：{room_id}"),
            Err(e) => println!("添加失败：{e}"),
        }
        return Ok(());
    }

    let minimized = args.iter().any(|a| a == "--minimized");
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size(initial_inner_size())
        .with_min_inner_size([720.0, 480.0])
        .with_title("RS录播姬")
        // 不设的话 eframe 用的是自带的默认图标，任务栏里看不到自己的标识
        .with_icon(load_window_icon());
    let options = eframe::NativeOptions {
        viewport,
        // 关窗后正常返回，让 App 的 Drop 收尾能跑到
        run_and_return: true,
        ..Default::default()
    };
    eframe::run_native(
        "RS录播姬",
        options,
        Box::new(|cc| {
            install_chinese_font(&cc.egui_ctx);
            let mut app = App::new();
            apply_style(&cc.egui_ctx, &app.th);
            if minimized {
                cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            Ok(Box::new(app))
        }),
    )
}


#[cfg(test)]
mod tests {
    use super::App;

    #[test]
    fn parse_room_input_variants() {
        assert_eq!(App::parse_room_input("12345").unwrap(), 12345);
        assert_eq!(App::parse_room_input(" https://live.bilibili.com/6789?x=1 ").unwrap(), 6789);
        assert_eq!(App::parse_room_input("https://live.bilibili.com/blanc/123").unwrap(), 123);
        assert_eq!(App::parse_room_input("https://live.bilibili.com/h5/456").unwrap(), 456);
        assert_eq!(App::parse_room_input("https://live.bilibili.com/1?room_id=999").unwrap(), 1);
        assert!(App::parse_room_input("").is_err());
        assert!(App::parse_room_input("abc").is_err());
        assert!(App::parse_room_input("https://space.bilibili.com/123").is_err());
        assert!(App::parse_room_input("0").is_err());
    }

    #[test]
    fn import_core_rooms_keeps_global_and_appends_new() {
        let dir = std::env::temp_dir().join(format!("rs-import-rooms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cur = dir.join("data").join("config.json");
        std::fs::create_dir_all(cur.parent().unwrap()).unwrap();
        let src = dir.join("old.json");

        let current = r#"{"version":3,"global":{"cuttingNumber":39},"rooms":[{"RoomId":{"HasValue":true,"Value":111},"AutoRecord":{"HasValue":true}}]}"#;
        std::fs::write(&cur, current).unwrap();
        let incoming = r#"{"Rooms":[{"RoomId":111},{"RoomId":{"Value":222}}],"Global":{"cuttingNumber":5}}"#;
        std::fs::write(&src, incoming).unwrap();

        let (added, skipped, backup) = super::import_core_rooms(&src, &cur).unwrap();
        assert_eq!((added, skipped), (1, 1));
        assert!(backup.is_some(), "覆盖前要留备份");
        assert_eq!(std::fs::read_to_string(backup.unwrap()).unwrap(), current);

        let merged: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cur).unwrap()).unwrap();
        // 全局设置保持原有，不被旧文件的 Global 覆盖
        assert_eq!(merged["global"]["cuttingNumber"], 39);
        let rooms = merged["rooms"].as_array().unwrap();
        assert_eq!(rooms.len(), 2);
        assert_eq!(super::config_room_id(&rooms[1]), Some(222));

        // 再导一次：没有新房间，不应写文件
        let again = super::import_core_rooms(&src, &cur).unwrap();
        assert_eq!(again.0, 0);
        assert!(again.2.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_core_config_backs_up_and_copies() {
        let dir = std::env::temp_dir().join(format!("rs-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("old.json");
        let target = dir.join("data").join("config.json");

        let first = r#"{"Global":{"CuttingMode":1},"Rooms":[{"RoomId":123}]}"#;
        std::fs::write(&src, first).unwrap();
        assert!(super::import_core_config(&src, &target).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), first);

        let second = r#"{"Global":{"CuttingMode":2},"Rooms":[]}"#;
        std::fs::write(&src, second).unwrap();
        let backup = super::import_core_config(&src, &target).unwrap().expect("第二次导入要留下备份");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), first);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), second);

        // 界面设置文件不能被当成核心配置导入
        std::fs::write(&src, r#"{"baseUrl":"http://localhost:2356"}"#).unwrap();
        assert!(super::import_core_config(&src, &target).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), second);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn name_matches_room_variants() {
        let ids = ["1743783069".to_string(), "545068".to_string()];
        // 默认模板：主播名-房间号，房间号在末尾
        assert!(App::name_matches_room("鱼吃鲨鲨-1743783069", &ids));
        // 上游旧模板：房间号-主播名
        assert!(App::name_matches_room("1743783069-鱼吃鲨鲨", &ids));
        // 只有房间号
        assert!(App::name_matches_room("1743783069", &ids));
        // 主播名里带连字符 / 双连字符 / 尾部连字符
        assert!(App::name_matches_room("-KUYO--2847897", &["2847897".to_string()]));
        assert!(App::name_matches_room("苏沐棠--13263410", &["13263410".to_string()]));
        assert!(App::name_matches_room("1766908278-亿杯希米露-", &["1766908278".to_string()]));
        // 短号
        assert!(App::name_matches_room("老实憨厚的笑笑-545068", &ids));
        // 不能误命中：数字只是名字的一部分
        assert!(!App::name_matches_room("17437830690-某人", &ids));
        assert!(!App::name_matches_room("主播1743783069", &ids));
    }

    #[test]
    fn find_recording_prefers_fresh_nonempty_file() {
        let dir = std::env::temp_dir().join(format!("rs-find-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let room_dir = dir.join("鱼吃鲨鲨-1743783069");
        std::fs::create_dir_all(&room_dir).unwrap();
        // 刚开录的空文件，不能返回
        std::fs::write(room_dir.join("空_000000-000000_x.flv"), b"").unwrap();
        // 有内容的老文件
        std::fs::write(room_dir.join("旧_000000-000000_x.flv"), vec![0u8; 4096]).unwrap();
        let ids = ["1743783069".to_string()];
        let found = App::find_recording_in(&dir, &ids).expect("应该找到有内容的 flv");
        assert_eq!(found.file_name().unwrap().to_string_lossy(), "旧_000000-000000_x.flv");

        // 其它房间目录不应被选中
        let other = dir.join("修修猫ww-26481217");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("x.flv"), vec![1u8; 8192]).unwrap();
        let found = App::find_recording_in(&dir, &ids).unwrap();
        assert!(found.starts_with(&room_dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stats_ignore_zeros_and_use_percentile() {
        use super::series::{Sample, Series};
        let mut s = Series::new(180);
        let push = |s: &mut Series, v: f64| s.push(Sample { time: 0.0, mbps: v, disk_mbps: 0.0 });
        // 本轮前两个点：首包 burst 与 0，都要被排除
        push(&mut s, 9.0);
        push(&mut s, 0.0);
        for v in [4.0, 4.2, 4.4, 4.6, 4.8, 5.0, 3.8, 3.6, 4.1, 4.3] { push(&mut s, v); }
        // 中途掉 0（本轮收尾/断流）也不参与统计
        push(&mut s, 0.0);
        let (avg, max, min) = s.stats();
        assert!((avg - 4.28).abs() < 0.01, "avg={avg}");
        assert!((min - 3.6).abs() < 0.001, "min={min}");
        assert!(max <= 5.0 && max >= 4.8, "max={max}");

        // 有效样本不足：谷值应为 NaN，界面显示「—」
        let mut tiny = Series::new(180);
        push(&mut tiny, 3.0);
        let (_, _, min) = tiny.stats();
        assert!(min.is_nan());
    }

    #[test]
    fn geometry_filter_drops_tiny_and_offscreen() {
        use super::launcher::usable_geometry;
        // ffplay 初始化阶段的迷你窗口：宽高不够，丢掉
        assert_eq!(usable_geometry(Some([-226, 300, 162, 77])), None);
        // 整块跑到屏幕外
        assert_eq!(usable_geometry(Some([-30000, 300, 960, 540])), None);
        // 正常尺寸原样保留
        assert_eq!(usable_geometry(Some([100, 100, 960, 540])), Some([100, 100, 960, 540]));
        assert_eq!(usable_geometry(None), None);
    }

    #[test]
    fn civil_days_to_date() {
        assert_eq!(super::civil_from_days(0), (1970, 1, 1));
        // 2026-11-30 距 1970-01-01 的天数
        assert_eq!(super::civil_from_days(20_787), (2026, 11, 30));
    }

    #[test]
    fn theme_mode_is_respected() {
        // 手动选过深色/浅色后，不再由系统主题决定
        assert!(super::theme_dark_for("dark"));
        assert!(!super::theme_dark_for("light"));
        assert_eq!(super::next_theme_mode(true), "light");
        assert_eq!(super::next_theme_mode(false), "dark");
        // 只有 system 才走每 5 秒检查系统主题的分支，手动选定后必须完全停掉
        assert!(super::follows_system("system"));
        assert!(super::follows_system(""));
        assert!(!super::follows_system("light"));
        assert!(!super::follows_system("dark"));
        // 设置文件里字段名是 camelCase，旧文件缺这个键时要能落到 system
        let cfg: super::Config = serde_json::from_str(r#"{"baseUrl":"http://localhost:2356"}"#).unwrap();
        assert_eq!(cfg.theme_mode, "system");
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"themeMode\":\"system\""));
    }
}
