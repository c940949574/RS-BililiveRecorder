//! 日志面板：核心日志与界面日志合并展示，可按级别过滤。
use crate::App;
use crate::api;
use crate::util::*;
use eframe::egui;

impl App {
    pub(crate) fn level_color(&self, level: &str) -> egui::Color32 {
        let l = level.to_ascii_lowercase();
        if l.starts_with("err") || l.contains("fatal") {
            self.th.bad
        } else if l.starts_with("warn") || l.starts_with("wrn") {
            self.th.warn
        } else {
            self.th.muted
        }
    }

    pub(crate) fn render_logs(&mut self, ctx: &egui::Context) {
        let mut open = self.show_logs;
        let th = self.th.clone();
        let level_filter = self.log_level.clone();

        egui::Window::new("日志")
            .open(&mut open)
            .resizable(true)
            .default_size(egui::vec2(880.0, 480.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("刷新").clicked() {
                        if let Ok(logs) = self.client.fetch_logs() {
                            self.logs = logs;
                        }
                    }
                    egui::ComboBox::from_id_salt("log_level")
                        .selected_text(match self.log_level.as_str() {
                            "Error" => "仅错误",
                            "Warning" => "仅警告",
                            "Information" => "仅信息",
                            _ => "全部级别",
                        })
                        .width(96.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.log_level, String::new(), "全部级别");
                            ui.selectable_value(
                                &mut self.log_level,
                                "Information".to_string(),
                                "仅信息",
                            );
                            ui.selectable_value(
                                &mut self.log_level,
                                "Warning".to_string(),
                                "仅警告",
                            );
                            ui.selectable_value(&mut self.log_level, "Error".to_string(), "仅错误");
                        });

                    let matches = |log: &&api::LogEntry| {
                        level_filter.is_empty() || log.level.eq_ignore_ascii_case(&level_filter)
                    };
                    if ui.button("复制当前列表").clicked() {
                        let mut text = String::new();
                        for log in self.logs.iter().rev().filter(matches) {
                            text.push_str(&format!(
                                "{} [{}] {}\n",
                                log.timestamp, log.level, log.message
                            ));
                        }
                        ui.ctx().copy_text(text);
                        self.status = "已复制日志".into();
                    }
                    let count = self.logs.iter().filter(matches).count();
                    ui.label(
                        egui::RichText::new(format!("共 {count} 条"))
                            .small()
                            .color(th.muted),
                    );
                });
                ui.separator();

                egui::ScrollArea::both()
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        egui::Grid::new("log_grid")
                            .num_columns(4)
                            .striped(true)
                            .spacing(egui::vec2(12.0, 2.0))
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new("时间").strong().small());
                                ui.label(egui::RichText::new("级别").strong().small());
                                ui.label(egui::RichText::new("房间").strong().small());
                                ui.label(egui::RichText::new("内容").strong().small());
                                ui.end_row();

                                for log in self.logs.iter().rev().take(300) {
                                    if !level_filter.is_empty()
                                        && !log.level.eq_ignore_ascii_case(&level_filter)
                                    {
                                        continue;
                                    }
                                    ui.label(
                                        egui::RichText::new(short_time(&log.timestamp))
                                            .small()
                                            .color(th.muted),
                                    );
                                    ui.label(
                                        egui::RichText::new(&log.level)
                                            .small()
                                            .color(self.level_color(&log.level)),
                                    );
                                    ui.label(
                                        egui::RichText::new(
                                            log.room_id.map(|r| r.to_string()).unwrap_or_default(),
                                        )
                                        .small()
                                        .color(th.muted),
                                    );
                                    ui.label(egui::RichText::new(&log.message).small())
                                        .on_hover_text(&log.message);
                                    ui.end_row();
                                }
                            });
                    });
            });
        self.show_logs = open;
    }
}
