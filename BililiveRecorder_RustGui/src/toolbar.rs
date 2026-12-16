//! 顶栏（工具栏）。从 main.rs 的 `update()` 里搬出来，只负责画，不掺业务逻辑。
//!
//! 顶栏只有一行，空间很紧：长文字一律截断 + `.truncate()`，
//! 否则在高 DPI / 大字号下会把右边的「日志 / 缩放 / 设置 / 退出」压住。

use crate::App;
use crate::launcher;
use crate::widgets::weak_text;
use eframe::egui;

/// 按字符数截断，超长补省略号（中文一个字算一个）
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    } else {
        s.to_string()
    }
}

impl App {
    pub(crate) fn render_toolbar(&mut self, ctx: &egui::Context) {
        let (core_text, core_color) = match self.launcher.state {
            launcher::CoreState::Ready => (clip(&self.launcher.state_text(), 26), self.th.ok),
            launcher::CoreState::Starting | launcher::CoreState::Pending => {
                (clip(&self.launcher.state_text(), 26), self.th.warn)
            }
            _ => (clip(&self.launcher.state_text(), 34), self.th.bad),
        };
        let status = clip(&self.status, 40);
        let rooms_len = self.rooms.len();

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.set_height(30.0);
                ui.add(egui::Label::new(
                    egui::RichText::new("录播姬")
                        .size(18.0)
                        .strong()
                        .color(self.th.text),
                ));
                ui.separator();
                ui.add(
                    egui::Label::new(egui::RichText::new(core_text).color(core_color)).truncate(),
                );
                if rooms_len > 0 {
                    ui.label(format!("{rooms_len} 个房间"));
                }
                if !status.is_empty() {
                    ui.separator();
                    ui.add(egui::Label::new(weak_text(&self.th, &status)).truncate());
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("退出")
                        .on_hover_text("停止录制并退出程序")
                        .clicked()
                    {
                        self.shutting_down = true;
                        self.gui_log("用户点击退出：停止录制核心并保存设置");
                        self.launcher.stop();
                        if let Err(e) = self.save_settings() {
                            self.gui_log(&format!("退出时保存设置失败：{e}"));
                        }
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if ui
                        .button("仅退出界面")
                        .on_hover_text(
                            "只关掉界面：录制核心留在后台继续录，正在写的切片不会断。\n\
                             下次打开界面会自动连上它，不会重复启动。\n\
                             想正常收尾再停，请重新打开界面后用左边的「退出」。",
                        )
                        .clicked()
                    {
                        self.shutting_down = true;
                        self.gui_log("用户点击仅退出界面：录制核心继续在后台运行");
                        self.launcher.detach_core();
                        if let Err(e) = self.save_settings() {
                            self.gui_log(&format!("退出时保存设置失败：{e}"));
                        }
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if ui.button("设置").clicked() {
                        self.show_settings ^= true;
                    }
                    self.render_zoom_menu(ui);
                    if ui.button("日志").clicked() {
                        self.show_logs ^= true;
                        if self.show_logs
                            && let Ok(logs) = self.client.fetch_logs()
                        {
                            self.logs = logs;
                        }
                    }
                    if ui
                        .button("诊断")
                        .on_hover_text(
                            "生成诊断报告：版本、核心状态、显卡与解码器、ffmpeg 是否找到、\n\
                             各房间有没有录像文件、两条日志的末尾，全部写进\n\
                             data\\diag-日期-时间.txt 并打开。找人排障时把这个文件发过去就行。",
                        )
                        .clicked()
                    {
                        self.gui_log("用户点击诊断：生成诊断报告");
                        match crate::diag::write_report(self) {
                            Ok(p) => {
                                self.status = format!("诊断报告：{}", p.display());
                                if let Err(e) = launcher::open_with_default(&p) {
                                    self.gui_log(&format!("打开诊断报告失败：{e}"));
                                }
                            }
                            Err(e) => self.status = format!("诊断报告生成失败：{e}"),
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        let (is_auto, is_light, is_dark) = (
                            self.cfg.theme_mode == "system",
                            self.cfg.theme_mode == "light",
                            self.cfg.theme_mode == "dark",
                        );
                        if ui
                            .selectable_label(is_auto, "🔄")
                            .on_hover_text("跟随系统：系统换深浅色，界面跟着换")
                            .clicked()
                        {
                            self.set_theme_mode("system", ctx);
                        }
                        if ui
                            .selectable_label(is_light, "☀")
                            .on_hover_text("固定浅色（不再跟随系统）")
                            .clicked()
                        {
                            self.set_theme_mode("light", ctx);
                        }
                        if ui
                            .selectable_label(is_dark, "🌙")
                            .on_hover_text("固定深色（不再跟随系统）")
                            .clicked()
                        {
                            self.set_theme_mode("dark", ctx);
                        }
                    });
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::clip;

    #[test]
    fn clip_keeps_short_and_trims_long() {
        assert_eq!(clip("abc", 5), "abc");
        assert_eq!(clip("abcde", 5), "abcde");
        assert_eq!(clip("abcdef", 5), "abcd…");
        // 中文按字符算，不按字节
        assert_eq!(clip("未找到录制核心 CLI 的路径", 6), "未找到录制…");
    }
}
