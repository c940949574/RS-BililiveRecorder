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
mod room_list;
mod room_ops;
mod room_settings;
mod app_state;
mod import_flow;
mod toolbar;
mod cli_args;
mod import;
mod dump;
mod dpi;
mod settings_panel;
mod shortcuts;
mod sparkline;
use api::{ApiClient, Room};
use dump::{dump_room, dump_settings};
use import::{import_core_config, import_core_rooms};
use eframe::egui;
use launcher::Launcher;
use serde_json::Value;
use series::{Sample, Series};
use theme::{apply_style, follows_system, install_chinese_font, next_theme_mode, read_system_dark, theme_dark_for, Theme};
use util::{civil_from_days, now_secs, DEFAULT_PORT};
use widgets::load_auto_icon;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod state;
pub(crate) use state::{Config, FieldState, ImportKind, ImportPreview, RoomDialog, RoomProbe, SettingsState, TEMPLATE_FIELD};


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
    /// 待确认「全部开启自动录制」
    confirm_auto_on: bool,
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
    /// 首帧的像素密度（系统 DPI），界面缩放以它为基准乘上去；0 = 还没取到
    zoom_base: f32,
    /// 启动时还有一次「恢复上次 uiZoom」没做（等 eframe 把系统 DPI 填好）
    zoom_restore: bool,
    /// 高缩放（200% 之类）下建窗尺寸会被算小，剩几次「把窗口改回目标尺寸」的机会
    size_fix: u8,
    /// 进程启动时刻，用来给恢复缩放留一点缓冲
    started: std::time::Instant,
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
            confirm_auto_on: false,
            auto_icon: None,
            player: None,
            disk_seen: HashMap::new(),
            zoom_base: 0.0,
            zoom_restore: true,
            size_fix: 3,
            started: Instant::now(),
        }
    }

    // ---------- 路径 ----------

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

        self.handle_shortcuts(ctx);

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

        // 录制核心：首次检查 → 自动拉起；没连上就每 5 秒重探一次。
        // 这样「先开界面、后起核心」或者「后来才把 cli 拷进目录」都能自己接上，
        // 不用再手点重试。
        let core_before = self.launcher.state_text();
        if self.launcher.state == launcher::CoreState::Pending || self.launcher.retry_due() {
            self.bootstrap();
        }
        self.launcher.tick();
        self.log_core_transition(&core_before);

        let dt = now.duration_since(self.last_poll).as_millis() as u64;
        if dt >= self.cfg.poll_ms {
            self.last_poll = now;
            self.poll();
        }

        // 顶栏：标题 / 核心状态 / 缩放 / 日志 / 设置 / 退出（实现在 toolbar.rs）
        self.render_toolbar(ctx);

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
            self.render_room_area(ui);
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


fn main() -> eframe::Result<()> {
    // 进程必须先声明 DPI 感知，winit 才能报出真实缩放；实现都在 dpi.rs
    dpi::enable_awareness();
    let args: Vec<String> = std::env::args().collect();
    // 命令行：解析全在 cli_args.rs，这里只负责执行
    let minimized = match cli_args::parse(&args) {
        cli_args::Command::Help => {
            println!("{}", cli_args::HELP);
            return Ok(());
        }
        cli_args::Command::Bad(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
        // 排错/迁移用：把旧的 config.json 导入到程序目录的 data 下
        cli_args::Command::ImportConfig(path) => {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from("."));
            let target = exe_dir.join("data").join("config.json");
            match import::import_core_config(&path, &target) {
                Ok(Some(b)) => println!(
                    "已导入 {} -> {}\n原配置备份在 {}",
                    path.display(),
                    target.display(),
                    b.display()
                ),
                Ok(None) => println!("已导入 {} -> {}（之前没有配置，无需备份）", path.display(), target.display()),
                Err(e) => {
                    eprintln!("导入失败：{e}");
                    std::process::exit(1);
                }
            }
            return Ok(());
        }
        // 排错用：不开界面，验证「读设置 -> 打包 -> 回写」这条链路
        cli_args::Command::DumpSettings { api } => {
            dump_settings(api);
            return Ok(());
        }
        // 排错用：验证单个房间设置的「读 -> 打包 -> 回写」
        cli_args::Command::DumpRoom { room_id, api } => {
            dump_room(room_id, api);
            return Ok(());
        }
        // 排错用：不开界面，单独跑一次「添加房间」前的有效性校验
        cli_args::Command::ProbeRoom(id) => {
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
        cli_args::Command::FindRecording { room_id, dir } => {
            let dir = dir.unwrap_or_else(|| {
                let c = App::load_settings();
                if c.work_dir.trim().is_empty() {
                    PathBuf::from(".")
                } else {
                    PathBuf::from(c.work_dir.trim())
                }
            });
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
        // 排错用：不开界面，走一遍「添加房间」的请求
        cli_args::Command::AddRoom { room_id, api } => {
            let mut cfg = App::load_settings();
            if let Some(url) = api {
                cfg.base_url = url;
            }
            let client = ApiClient::new(cfg.base_url.clone(), None, None);
            match client.add_room(room_id, true) {
                Ok(()) => println!("添加成功：{room_id}"),
                Err(e) => println!("添加失败：{e}"),
            }
            return Ok(());
        }
        cli_args::Command::Run { minimized } => minimized,
    };
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size(dpi::initial_inner_size(App::load_settings().ui_zoom))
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
            // 内置缩放只认 Shift+=（Key::Plus），Ctrl+= 按下去没反应；
            // 统一关掉，交给 shortcuts 模块处理并落盘
            cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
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
