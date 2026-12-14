//! 配色与全局样式：深色/浅色两套，跟随系统时每 5 秒检查一次。
use eframe::egui;
use std::path::{Path, PathBuf};

/// 界面配色：深色 / 浅色两套，跟随系统切换
#[derive(Clone)]
pub struct Theme {
    pub dark: bool,
    pub bg: egui::Color32,
    pub card: egui::Color32,
    pub hover: egui::Color32,
    pub input: egui::Color32,
    pub line: egui::Color32,
    pub text: egui::Color32,
    pub muted: egui::Color32,
    pub up: egui::Color32,
    pub up_soft: egui::Color32,
    pub short: egui::Color32,
    pub long: egui::Color32,
    pub ok: egui::Color32,
    pub warn: egui::Color32,
    pub bad: egui::Color32,
    /// 折线图面积填充
    pub area: egui::Color32,
    /// 状态胶囊底色
    pub pill: egui::Color32,
    /// 卡片阴影
    pub card_shadow: egui::Shadow,
}

impl Theme {
    pub fn new(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                bg: egui::Color32::from_rgb(0x17, 0x18, 0x1C),
                card: egui::Color32::from_rgb(0x1E, 0x20, 0x25),
                hover: egui::Color32::from_rgb(0x2A, 0x2D, 0x33),
                input: egui::Color32::from_rgb(0x10, 0x11, 0x14),
                line: egui::Color32::from_rgba_premultiplied(26, 26, 26, 26),
                text: egui::Color32::from_rgb(0xF2, 0xF3, 0xF5),
                muted: egui::Color32::from_rgb(0x8A, 0x8D, 0x93),
                up: egui::Color32::from_rgb(226, 75, 74),
                up_soft: egui::Color32::from_rgb(240, 149, 149),
                short: egui::Color32::from_rgb(239, 159, 39),
                long: egui::Color32::from_rgb(85, 183, 235),
                ok: egui::Color32::from_rgb(96, 190, 120),
                warn: egui::Color32::from_rgb(239, 159, 39),
                bad: egui::Color32::from_rgb(226, 75, 74),
                area: egui::Color32::from_rgba_unmultiplied(226, 75, 74, 36),
                pill: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 10),
                card_shadow: egui::Shadow {
                    offset: [0, 2],
                    blur: 14,
                    spread: 0,
                    color: egui::Color32::from_rgba_unmultiplied(0, 0, 0, 110),
                },
            }
        } else {
            Self {
                dark,
                bg: egui::Color32::from_rgb(0xF2, 0xF3, 0xF5),
                card: egui::Color32::from_rgb(0xFF, 0xFF, 0xFF),
                hover: egui::Color32::from_rgb(0xE8, 0xEA, 0xED),
                input: egui::Color32::from_rgb(0xFF, 0xFF, 0xFF),
                line: egui::Color32::from_rgba_premultiplied(0, 0, 0, 36),
                text: egui::Color32::from_rgb(0x1B, 0x1D, 0x22),
                muted: egui::Color32::from_rgb(0x6B, 0x6F, 0x76),
                up: egui::Color32::from_rgb(0xA3, 0x2D, 0x2D),
                up_soft: egui::Color32::from_rgb(0xA3, 0x2D, 0x2D),
                short: egui::Color32::from_rgb(0x85, 0x4F, 0x0B),
                long: egui::Color32::from_rgb(0x18, 0x5F, 0xA5),
                ok: egui::Color32::from_rgb(0x0F, 0x6E, 0x56),
                warn: egui::Color32::from_rgb(0x85, 0x4F, 0x0B),
                bad: egui::Color32::from_rgb(0xA3, 0x2D, 0x2D),
                area: egui::Color32::from_rgba_unmultiplied(163, 45, 45, 30),
                pill: egui::Color32::from_rgba_unmultiplied(0, 0, 0, 10),
                card_shadow: egui::Shadow {
                    offset: [0, 1],
                    blur: 12,
                    spread: 0,
                    color: egui::Color32::from_rgba_unmultiplied(0, 0, 0, 30),
                },
            }
        }
    }

    pub fn label(&self) -> &'static str {
        if self.dark { "深色" } else { "浅色" }
    }
}

/// 读取 Windows 系统主题；true = 深色
#[cfg(windows)]
pub fn read_system_dark() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    let hk = winreg::RegKey::predef(HKEY_CURRENT_USER);
    hk.open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|k| k.get_value::<u32, _>("AppsUseLightTheme"))
        .map(|v| v == 0)
        .unwrap_or(true)
}

#[cfg(not(windows))]
pub fn read_system_dark() -> bool {
    true
}

/// 按设置决定深色/浅色：手动选过就听用户的，只有 system（或空值）才跟系统
pub fn theme_dark_for(mode: &str) -> bool {
    match mode {
        "dark" => true,
        "light" => false,
        _ => read_system_dark(),
    }
}

#[allow(dead_code)] // 目前只有单测在核对它
pub fn next_theme_mode(dark: bool) -> &'static str {
    if dark { "light" } else { "dark" }
}

/// 是否跟随系统配色：只有 system（或未知值）才跟随，手动选过深色/浅色就固定住
pub fn follows_system(mode: &str) -> bool {
    !matches!(mode, "dark" | "light")
}

/// 把主题套到 egui 全局样式上
pub fn apply_style(ctx: &egui::Context, th: &Theme) {
    let mut style = (*ctx.style()).clone();
    let v = &mut style.visuals;
    v.dark_mode = th.dark;
    v.panel_fill = th.bg;
    v.window_fill = th.card;
    v.extreme_bg_color = th.input;
    v.faint_bg_color = th.card;
    v.override_text_color = Some(th.text);
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(0.5_f32, th.line);
    v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, th.text);
    v.widgets.inactive.bg_fill = th.card;
    v.widgets.inactive.weak_bg_fill = th.card;
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, th.line);
    v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, th.text);
    v.widgets.hovered.bg_fill = th.hover;
    v.widgets.hovered.weak_bg_fill = th.hover;
    v.widgets.hovered.bg_stroke = egui::Stroke::new(
        0.5_f32,
        if th.dark {
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 60)
        } else {
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, 50)
        },
    );
    // strong()/weak() 文本不走 override_text_color，分别取 active/inactive 的字色
    v.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, th.text);
    v.widgets.active.bg_fill = th.hover;
    v.widgets.active.weak_bg_fill = th.hover;
    v.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, th.text);
    v.selection.bg_fill = th.area;
    v.selection.stroke = egui::Stroke::new(1.0_f32, th.up);
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 4.0);
    // 统一控件高度，避免同一行里按钮 / 输入框 / 下拉框高低不齐
    style.spacing.interact_size = egui::vec2(24.0, 26.0);
    ctx.set_style(style);
}

/// 安装中文字体：优先用程序目录 `fonts/` 里自带的字体，其次系统字体。
/// 不硬编码用户名，换机器、换安装位置都能找到字体。
pub fn install_chinese_font(ctx: &egui::Context) {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let mut candidates: Vec<PathBuf> = Vec::new();

    // 1) 随包分发的字体：fonts/ 下的 ttf/ttc/otf，按文件名排序保证结果稳定
    if let Ok(entries) = std::fs::read_dir(exe_dir.join("fonts")) {
        let mut bundled: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && is_font_file(p))
            .collect();
        bundled.sort();
        candidates.extend(bundled);
    }

    // 2) Windows 自带字体（同时覆盖简体和繁体）
    let fonts_dir = std::env::var("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    for name in [
        "msyh.ttc",
        "msyhbd.ttc",
        "msyhl.ttc",
        "simhei.ttf",
        "deng.ttf",
        "simsun.ttc",
    ] {
        candidates.push(fonts_dir.join(name));
    }

    // 3) 用户自己装的字体目录（MiSans 等）
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let dir = Path::new(&local)
            .join("Microsoft")
            .join("Windows")
            .join("Fonts");
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut user: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| is_font_file(p))
                .collect();
            user.sort();
            candidates.extend(user);
        }
    }

    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "chinese".to_owned(),
                egui::FontData::from_owned(bytes).into(),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "chinese".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .insert(0, "chinese".to_owned());
            ctx.set_fonts(fonts);
            return;
        }
    }
}

pub fn is_font_file(p: &Path) -> bool {
    p.extension()
        .map(|e| {
            let e = e.to_string_lossy().to_ascii_lowercase();
            e == "ttf" || e == "ttc" || e == "otf"
        })
        .unwrap_or(false)
}
