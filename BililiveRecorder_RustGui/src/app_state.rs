//! App 的基础设施：data 目录里各种文件的位置、日志落盘、设置的读写、主题切换、
//! 录制核心的首次启动与重连。
//!
//! 从 main.rs 的 `impl App` 里搬出来；main 只保留 `new()` 这块「拼装」。

use crate::*;
use eframe::egui;
use std::path::PathBuf;

impl App {
    pub(crate) fn data_dir(&self) -> PathBuf {
        self.exe_dir.join("data")
    }
    pub(crate) fn settings_file(&self) -> PathBuf {
        self.data_dir().join("gui-settings.json")
    }
    pub(crate) fn core_config_file(&self) -> PathBuf {
        self.data_dir().join("config.json")
    }
    pub(crate) fn cli_log_file(&self) -> PathBuf {
        self.data_dir().join("cli.log")
    }
    pub(crate) fn gui_log_file(&self) -> PathBuf {
        self.data_dir().join("gui.log")
    }

    /// 把 GUI 自身的错误追加到 data/gui.log（写不进去也不影响运行）
    pub(crate) fn gui_log(&self, msg: &str) {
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
    pub(crate) fn work_dir(&self) -> PathBuf {
        let raw = self.cfg.work_dir.trim_matches('"').trim();
        if raw.is_empty() {
            return self.exe_dir.join("录播文件");
        }
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            self.exe_dir.join(p)
        }
    }

    pub(crate) fn load_settings() -> Config {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let file = exe_dir.join("data").join("gui-settings.json");
        std::fs::read_to_string(file)
            .ok()
            .and_then(|s| serde_json::from_str::<Config>(&s).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save_settings(&self) -> Result<(), String> {
        let dir = self.data_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}：{e}", dir.display()))?;
        let mut cfg = self.cfg.clone();
        cfg.work_dir = self.work_dir_str.trim_matches('"').trim().to_string();
        let json = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
        std::fs::write(self.settings_file(), json)
            .map_err(|e| format!("{}：{e}", self.settings_file().display()))?;
        // 存完立刻让播放器用上新选项；正在播的片子下次起播/拖动才换
        crate::player::apply_prefs(&cfg.player_decode, &cfg.player_gpu, cfg.player_low_latency);
        Ok(())
    }

    pub(crate) fn set_theme_mode(&mut self, mode: &str, ctx: &egui::Context) {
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

    pub(crate) fn bootstrap(&mut self) {
        let cfg_port = port_of(&self.cfg.base_url).unwrap_or(DEFAULT_PORT);
        let cli = launcher::find_cli(&self.exe_dir);
        let config_file = self.core_config_file();
        let work_dir = self.work_dir();
        let log_file = self.cli_log_file();
        match self.launcher.bootstrap(
            self.cfg.auto_launch,
            cli,
            cfg_port,
            &config_file,
            &work_dir,
            &log_file,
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

    /// 录制核心状态变了才写日志。
    /// 每 5 秒都会重探一次，只认「结果」状态（就绪 / 找不到 / 失败 / 关闭），
    /// 不然 gui.log 会被「正在检查…」刷满。
    pub(crate) fn log_core_transition(&mut self, before: &str) {
        let after = self.launcher.state_text();
        if after == before {
            return;
        }
        let reportable = matches!(
            self.launcher.state,
            launcher::CoreState::Ready
                | launcher::CoreState::NotFound(_)
                | launcher::CoreState::Failed(_)
                | launcher::CoreState::Disabled
        );
        if !reportable {
            return;
        }
        self.gui_log(&format!("录制核心：{after}"));
        if matches!(self.launcher.state, launcher::CoreState::NotFound(_)) {
            // 详细查找范围只进日志，顶栏放不下
            self.gui_log(&format!(
                "已查路径：{}",
                launcher::cli_search_paths(&self.exe_dir)
            ));
        }
    }

    pub(crate) fn reconnect(&mut self) {
        let u = if self.cfg.username.is_empty() {
            None
        } else {
            Some(self.cfg.username.clone())
        };
        let p = if self.cfg.password.is_empty() {
            None
        } else {
            Some(self.cfg.password.clone())
        };
        self.client = ApiClient::new(self.cfg.base_url.clone(), u, p);
        let auth = api::build_auth_header(&self.cfg.username, &self.cfg.password);
        self.launcher.set_endpoint(&self.cfg.base_url, auth);
        self.status = "已重连".into();
        self.last_poll = Instant::now() - Duration::from_secs(10);
        // 换了核心，之前读到的设置作废
        self.settings = SettingsState::default();
    }
}
