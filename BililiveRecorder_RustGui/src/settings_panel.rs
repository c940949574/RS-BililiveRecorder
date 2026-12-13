//! 设置面板：全局设置与录制参数。
use crate::App;
use crate::config;
use crate::config_edit::render_field_row;
use crate::launcher;
use crate::theme::{Theme, apply_style, theme_dark_for};
use crate::widgets::*;
use crate::{ImportKind, TEMPLATE_FIELD};
use eframe::egui;
use serde_json::Value;

impl App {
    pub(crate) fn render_settings(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let work_dir = self.work_dir();
        let data_dir = self.data_dir();
        egui::Window::new("设置")
            .open(&mut open)
            .resizable(true)
            .default_size(egui::vec2(760.0, 620.0))
            .min_width(620.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.settings_tab, 0, "连接与界面");
                    ui.selectable_value(&mut self.settings_tab, 1, "常用录制");
                    ui.selectable_value(&mut self.settings_tab, 2, "高级录制");
                });
                ui.separator();

                egui::ScrollArea::vertical()
                    .max_height(540.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        match self.settings_tab {
                            1 => self.render_recording_settings(ui, false),
                            2 => self.render_recording_settings(ui, true),
                            _ => {
                                ui.label("连接");
                                ui.label("API 地址");
                                ui.text_edit_singleline(&mut self.cfg.base_url);
                                ui.horizontal(|ui| {
                                    ui.label("用户名");
                                    ui.text_edit_singleline(&mut self.cfg.username);
                                    ui.label("密码");
                                    ui.add(egui::TextEdit::singleline(&mut self.cfg.password).password(true));
                                });

                                ui.separator();
                                ui.label("界面配色");
                                ui.horizontal(|ui| {
                                    let mut mode = if self.cfg.theme_mode == "dark" || self.cfg.theme_mode == "light" {
                                        self.cfg.theme_mode.clone()
                                    } else { "system".to_string() };
                                    let mut changed = false;
                                    for (val, text) in [("system", "跟随系统"), ("dark", "深色"), ("light", "浅色")] {
                                        if ui.radio_value(&mut mode, val.to_string(), text).changed() { changed = true; }
                                    }
                                    if changed {
                                        self.cfg.theme_mode = mode;
                                        self.th = Theme::new(theme_dark_for(&self.cfg.theme_mode));
                                        apply_style(ctx, &self.th);
                                        if let Err(e) = self.save_settings() {
                                            self.gui_log(&format!("保存配色设置失败：{e}"));
                                        }
                                    }
                                });

                                ui.separator();
                                ui.label("界面缩放");
                                self.render_zoom_row(ui);

                                ui.separator();
                                ui.label("录制核心");
                                ui.checkbox(&mut self.cfg.auto_launch, "连不上时自动启动 cli 文件夹里的录制核心");
                                ui.checkbox(
                                    &mut self.cfg.minimize_on_close,
                                    "点关闭按钮时最小化，录制继续（从任务栏点回来）",
                                );
                                ui.label("录制文件保存目录（修改保存后自动重启录制核心）");
                                ui.horizontal(|ui| {
                                    ui.text_edit_singleline(&mut self.work_dir_str);
                                    if ui.small_button("浏览…").clicked() {
                                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                            self.work_dir_str = dir.display().to_string();
                                        }
                                    }
                                });
                                ui.horizontal(|ui| {
                                    if ui.small_button("打开保存目录").clicked() {
                                        let _ = std::fs::create_dir_all(&work_dir);
                                        match launcher::open_with_default(&work_dir) {
                                            Ok(()) => self.status = format!("已打开 {}", work_dir.display()),
                                            Err(e) => self.status = e,
                                        }
                                    }
                                    if ui.small_button("打开数据目录").clicked() {
                                        let _ = std::fs::create_dir_all(&data_dir);
                                        match launcher::open_with_default(&data_dir) {
                                            Ok(()) => self.status = format!("已打开 {}", data_dir.display()),
                                            Err(e) => self.status = e,
                                        }
                                    }
                                    if self.launcher.pid().is_some() && ui.small_button("重启录制核心").clicked() {
                                        self.launcher.stop();
                                        self.launcher.reset();
                                    }
                                });

                                ui.separator();
                                ui.label("从旧设置文件导入");
                                ui.horizontal(|ui| {
                                    if ui.button("选择设置文件…").clicked() {
                                        if let Some(f) = rfd::FileDialog::new()
                                            .add_filter("设置文件", &["json"])
                                            .pick_file()
                                        {
                                            self.begin_import(f);
                                        }
                                    }
                                    ui.label(weak_text(&self.th, "支持旧版的 config.json 或 gui-settings.json"));
                                });
                                if let Some(p) = self.import_preview.clone() {
                                    ui.group(|ui| {
                                        ui.label(format!(
                                            "{}（{}）",
                                            p.file_name,
                                            if p.kind == ImportKind::Core { "核心配置" } else { "界面设置" }
                                        ));
                                        ui.label(weak_text(&self.th, &p.summary));
                                        ui.horizontal(|ui| {
                                            if ui.button("确认导入").clicked() {
                                                self.apply_import(false);
                                            }
                                            if p.kind == ImportKind::Core
                                                && ui
                                                    .button("仅导入房间")
                                                    .on_hover_text("只把房间合并进现有配置，保留当前的全局录制设置")
                                                    .clicked()
                                            {
                                                self.apply_import(true);
                                            }
                                            if ui.small_button("取消").clicked() {
                                                self.import_preview = None;
                                            }
                                        });
                                    });
                                }

                                ui.separator();
                                ui.label("折线图");
                                ui.label("轮询间隔（毫秒）");
                                ui.add(egui::Slider::new(&mut self.cfg.poll_ms, 500..=10000));
                                ui.label("折线图最大点数");
                                ui.add(egui::Slider::new(&mut self.cfg.max_points, 30..=600));
                                ui.horizontal(|ui| {
                                    ui.label("短期均线");
                                    ui.add(egui::DragValue::new(&mut self.cfg.ma_short).range(2..=30));
                                    ui.label("长期均线");
                                    ui.add(egui::DragValue::new(&mut self.cfg.ma_long).range(3..=60));
                                });

                                ui.separator();
                                ui.label("播放");
                                ui.label("ffmpeg 所在位置（可填 ffmpeg.exe、ffplay.exe 或所在目录；留空用程序目录，需要 ffmpeg.exe 与 ffprobe.exe）");
                                ui.text_edit_singleline(&mut self.cfg.player_path);

                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label("控制条不透明度");
                                    let r = ui.add(
                                        egui::Slider::new(&mut self.cfg.player_overlay_alpha, 0.30..=0.95)
                                            .fixed_decimals(2),
                                    );
                                    if r.drag_stopped() || (r.changed() && !r.dragged()) {
                                        if let Err(e) = self.save_settings() {
                                            self.gui_log(&format!("保存播放器设置失败：{e}"));
                                        }
                                    }
                                });
                                ui.label(weak_text(
                                    &self.th,
                                    "播放器里鼠标移上去才弹出的控制条；只作用于背景，文字始终清晰",
                                ));

                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label("弹幕不透明度");
                                    let r = ui.add(
                                        egui::Slider::new(&mut self.cfg.player_dm_alpha, 0.15..=1.0)
                                            .fixed_decimals(2),
                                    );
                                    if r.drag_stopped() || (r.changed() && !r.dragged()) {
                                        if let Err(e) = self.save_settings() {
                                            self.gui_log(&format!("保存弹幕设置失败：{e}"));
                                        }
                                    }
                                });
                                ui.label(weak_text(
                                    &self.th,
                                    "默认 50%：半透明的弹幕看得清又不糊住画面；播放器底栏里的滑块可以临时改",
                                ));

                                ui.separator();
                                if ui.button("保存并重连").clicked() {
                                    let old_wd = self.cfg.work_dir.clone();
                                    self.cfg.work_dir = self.work_dir_str.trim_matches('"').trim().to_string();
                                    let work_dir_changed = old_wd != self.cfg.work_dir;
                                    match self.save_settings() {
                                        Ok(()) => {
                                            // 目录变了就重启核心，让新目录立即生效（核心是 GUI 拉起时才传目录）
                                            if work_dir_changed && self.launcher.pid().is_some() {
                                                self.launcher.stop();
                                                self.launcher.reset();
                                                self.status = "工作目录已更改，录制核心正在重启…".into();
                                            }
                                            self.reconnect();
                                        }
                                        Err(e) => self.status = e,
                                    }
                                }
                            }
                        }
                    });
            });
        self.show_settings = open;
    }

    /// 录制核心的全局设置。advanced=true 时只显示网络/时序/脚本这几组。
    pub(crate) fn render_recording_settings(&mut self, ui: &mut egui::Ui, advanced: bool) {
        let mut save = false;
        {
            let App {
                settings,
                client,
                th,
                ..
            } = self;

            if let Some(err) = &settings.error {
                ui.colored_label(th.bad, err);
                if ui.button("重新读取").clicked() {
                    settings.error = None;
                    settings.loaded = false;
                }
                return;
            }
            if !settings.loaded {
                ui.label("正在读取录制设置…");
                return;
            }

            let groups: &[&str] = if advanced {
                &["网络", "时序（高级）", "脚本（高级）"]
            } else {
                &["录制", "弹幕", "文件与命名", "通知与集成"]
            };

            for group in groups {
                egui::CollapsingHeader::new(*group)
                    .default_open(true)
                    .show(ui, |ui| {
                        for field in config::FIELDS.iter().filter(|f| f.group == *group) {
                            let Some(state) = settings.fields.get_mut(field.key) else { continue };
                            let default = settings
                                .defaults
                                .get(field.default_key)
                                .cloned()
                                .unwrap_or(Value::Null);
                            render_field_row(ui, field, state, &default, th);

                            // Rust 核心不读的项：直接标出来，免得改了半天空转
                            if let Some(why) = config::unsupported_reason(field.key) {
                                ui.horizontal(|ui| {
                                    ui.add_space(2.0);
                                    ui.colored_label(
                                        th.warn,
                                        egui::RichText::new(format!("· Rust 核心不生效：{why}")).size(10.5),
                                    );
                                });
                            }

                            if field.key == TEMPLATE_FIELD {
                                ui.horizontal(|ui| {
                                    if ui.button("用示例数据测试").clicked() {
                                        let template = settings
                                            .fields
                                            .get(TEMPLATE_FIELD)
                                            .and_then(|s| s.value.as_str())
                                            .unwrap_or_default()
                                            .to_string();
                                        match client.generate_file_name(&template) {
                                            Ok(check) => {
                                                settings.template_check = Some(check);
                                                settings.template_check_error = None;
                                            }
                                            Err(e) => {
                                                settings.template_check = None;
                                                settings.template_check_error = Some(e);
                                            }
                                        }
                                    }
                                    if let Some(check) = &settings.template_check {
                                        if check.ok {
                                            ui.colored_label(th.ok, format!("→ {}", check.relative));
                                        } else {
                                            ui.colored_label(th.bad, format!("模板有问题：{} → {}", check.message, check.relative));
                                        }
                                    }
                                    if let Some(e) = &settings.template_check_error {
                                        ui.colored_label(th.bad, format!("测试失败：{e}"));
                                    }
                                });
                                ui.label(
                                    egui::RichText::new(
                                        "可用变量：roomId、shortId、name、uid、title、areaParent、areaChild、partIndex、qn、now；\
                                         过滤器有 unescape、format_date、time_zone、format_qn 等，写法同 Fluid 模板。",
                                    )
                                    .small()
                                    .color(th.muted),
                                );
                            }
                        }
                    });
            }

            ui.add_space(6.0);
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("保存录制设置").clicked() {
                    save = true;
                }
                if ui.button("全部使用默认").clicked() {
                    for state in settings.fields.values_mut() {
                        state.enabled = false;
                    }
                    save = true;
                }
                if ui.button("重新读取").clicked() {
                    settings.loaded = false;
                    settings.error = None;
                    settings.note = None;
                }
                if let Some(note) = &settings.note {
                    ui.label(egui::RichText::new(note).color(th.muted));
                }
            });
            ui.label(
                egui::RichText::new(
                    "勾选框 = 覆盖默认值；不勾选就跟随「全部使用默认」里的核心默认值。",
                )
                .small()
                .color(th.muted),
            );
        }

        if save {
            self.save_recording_settings();
        }
    }
}
