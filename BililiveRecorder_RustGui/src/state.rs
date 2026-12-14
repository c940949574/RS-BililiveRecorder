//! App 的状态类型：持久化设置、设置面板/房间弹窗的临时状态、导入预览、房间探测结果。
//!
//! 单独一个文件，main.rs 里只剩 `App` 和启动流程；
//! 根模块用 `pub(crate) use state::*;` 把它们再导出，其它模块照旧 `crate::Config` 直接引用。

use crate::api;
use crate::util::DEFAULT_PORT;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// 持久化到 data/gui-settings.json 的设置
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Config {
    pub(crate) base_url: String,
    pub(crate) username: String,
    pub(crate) password: String,
    pub(crate) poll_ms: u64,
    pub(crate) max_points: usize,
    pub(crate) ma_short: usize,
    pub(crate) ma_long: usize,
    pub(crate) auto_launch: bool,
    /// ffmpeg 位置（ffmpeg.exe / ffplay.exe / 目录都认）；空 = 用程序同目录
    pub(crate) player_path: String,
    /// 播放器窗口 [左, 上, 宽, 高]；播放器退出时自动记住，下次按此打开
    pub(crate) player_geometry: Option<[i32; 4]>,
    /// 播放器底部控制浮层的背景不透明度（0.30–0.95，越小越透）
    pub(crate) player_overlay_alpha: f32,
    /// 弹幕默认不透明度（0.15–1.0）。默认 0.50：半透明既能看清又不糊画面
    pub(crate) player_dm_alpha: f32,
    /// 解码方式：auto 硬解优先、失败退回软解 / cpu 纯软解（不碰显卡）
    pub(crate) player_decode: String,
    /// 首选显卡：auto 跟随显示器 / nvidia / amd / intel
    pub(crate) player_gpu: String,
    /// 硬解低延迟（MF_LOW_LATENCY）。关掉会攒满一个 GOP 才吐帧，只用于排错对比
    pub(crate) player_low_latency: bool,
    /// 录制文件保存目录；空 = 程序同目录下的「录播文件」
    pub(crate) work_dir: String,
    /// 点关闭按钮时只最小化，录制核心继续跑（从任务栏点回来即可）
    pub(crate) minimize_on_close: bool,
    /// 界面配色：system 跟随系统 / dark 深色 / light 浅色；手动选过就不再跟系统
    pub(crate) theme_mode: String,
    /// 界面缩放，1.0 = 100%；Ctrl +/- / 0、工具栏菜单、设置里的按钮共用
    pub(crate) ui_zoom: f32,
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
            player_overlay_alpha: 0.70,
            player_dm_alpha: 0.50,
            player_decode: "auto".into(),
            player_gpu: "auto".into(),
            player_low_latency: true,
            work_dir: String::new(),
            minimize_on_close: false,
            theme_mode: "system".into(),
            ui_zoom: 1.0,
        }
    }
}

/// 录制核心的全局设置界面状态
#[derive(Clone)]
pub(crate) struct FieldState {
    /// 是否覆盖默认值（对应核心的 hasValue）
    pub(crate) enabled: bool,
    /// 当前值；未覆盖时这里放的是默认值，只用于展示
    pub(crate) value: Value,
}

#[derive(Default)]
pub(crate) struct SettingsState {
    pub(crate) loaded: bool,
    pub(crate) error: Option<String>,
    pub(crate) fields: std::collections::HashMap<&'static str, FieldState>,
    pub(crate) defaults: std::collections::HashMap<&'static str, Value>,
    pub(crate) template_check: Option<api::TemplateCheck>,
    pub(crate) template_check_error: Option<String>,
    pub(crate) note: Option<String>,
}

/// 单个房间的设置弹窗
pub(crate) struct RoomDialog {
    #[allow(dead_code)] // 弹窗的身份键，现在只靠 room_id 对上，留着防重
    pub(crate) key: String,
    pub(crate) room_id: i64,
    pub(crate) name: String,
    pub(crate) auto_record: bool,
    pub(crate) fields: std::collections::HashMap<&'static str, FieldState>,
    /// 每个字段「跟随全局」时继承到的值，仅用于展示
    pub(crate) defaults: std::collections::HashMap<&'static str, Value>,
    pub(crate) loaded: bool,
    pub(crate) error: Option<String>,
    pub(crate) note: Option<String>,
}

/// 导入旧设置时识别出的文件类型
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ImportKind {
    /// 录制核心的 config.json（含 Global + Rooms）
    Core,
    /// 界面自己的 gui-settings.json
    Gui,
}

/// 添加房间前的探测结果
pub(crate) enum RoomProbe {
    /// 房间存在：真实房间号、主播名、开播状态
    Valid {
        room_id: i64,
        uname: String,
        live: i64,
    },
    /// B 站明确说没有这个房间
    Invalid(String),
    /// 网络等问题，无法判断：只提示，不拦添加
    Unknown(String),
}

/// 选好文件后先预览，确认了才真正覆盖
#[derive(Clone)]
pub(crate) struct ImportPreview {
    pub(crate) path: PathBuf,
    pub(crate) file_name: String,
    pub(crate) kind: ImportKind,
    /// 展示给用户的一句话说明，例如「核心配置：3 个房间，全局设置 12 项」
    pub(crate) summary: String,
    /// 导入核心配置后是否要重启核心
    pub(crate) restart_core: bool,
}

pub(crate) const TEMPLATE_FIELD: &str = "optionalFileNameRecordTemplate";
