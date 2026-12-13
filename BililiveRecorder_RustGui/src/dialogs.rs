//! 弹窗：单房间设置、删除确认、批量关闭自动录制。
use crate::App;
use crate::config;
use crate::config_edit::render_field_row;
use eframe::egui;
use serde_json::Value;

impl App {
    /// 单房间设置弹窗
    pub(crate) fn render_room_dialog(&mut self, ctx: &egui::Context) {
        let th = self.th.clone();
        let mut open = true;
        let mut cancel = false;
        let mut save = false;
        let mut reload = false;

        if let Some(dialog) = self.room_dialog.as_mut() {
            egui::Window::new(format!("房间设置 · {}", dialog.name))
                .open(&mut open)
                .resizable(true)
                .default_size(egui::vec2(660.0, 560.0))
                .show(ctx, |ui| {
                    if let Some(err) = &dialog.error {
                        ui.colored_label(th.bad, err);
                        if ui.button("重新读取").clicked() {
                            reload = true;
                        }
                        return;
                    }
                    if !dialog.loaded {
                        ui.label("正在读取房间设置…");
                        return;
                    }

                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("房间 {}", dialog.room_id))
                                .small()
                                .color(th.muted),
                        );
                        ui.separator();
                        ui.checkbox(&mut dialog.auto_record, "开播时自动录制");
                    });
                    ui.label(
                        egui::RichText::new(
                            "勾选的项覆盖全局设置；不勾选就跟随全局（右边灰字是当前全局值）。",
                        )
                        .small()
                        .color(th.muted),
                    );
                    ui.separator();

                    egui::ScrollArea::vertical()
                        .max_height(400.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for group in ["录制", "弹幕"] {
                                egui::CollapsingHeader::new(group).default_open(true).show(
                                    ui,
                                    |ui| {
                                        for field in
                                            config::room_fields().filter(|f| f.group == group)
                                        {
                                            let Some(state) = dialog.fields.get_mut(field.key)
                                            else {
                                                continue;
                                            };
                                            let default = dialog
                                                .defaults
                                                .get(field.key)
                                                .cloned()
                                                .unwrap_or(Value::Null);
                                            render_field_row(ui, field, state, &default, &th);
                                            if let Some(why) = config::unsupported_reason(field.key)
                                            {
                                                ui.colored_label(
                                                    th.warn,
                                                    egui::RichText::new(format!(
                                                        "· Rust 核心不生效：{why}"
                                                    ))
                                                    .size(10.5),
                                                );
                                            }
                                        }
                                    },
                                );
                            }
                        });

                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("保存").clicked() {
                            save = true;
                        }
                        if ui.button("取消").clicked() {
                            cancel = true;
                        }
                        if ui.button("全部跟随全局").clicked() {
                            for state in dialog.fields.values_mut() {
                                state.enabled = false;
                            }
                            save = true;
                        }
                        if let Some(note) = &dialog.note {
                            ui.label(egui::RichText::new(note).color(th.muted));
                        }
                    });
                });
        }

        if save {
            self.save_room_settings();
        }
        if reload {
            self.load_room_settings();
        }
        if cancel {
            open = false;
        }
        if !open {
            self.room_dialog = None;
        }
    }

    pub(crate) fn render_confirm_dialogs(&mut self, ctx: &egui::Context) {
        if let Some((key, name)) = self.pending_delete.clone() {
            let mut open = true;
            let mut cancel = false;
            let mut confirm = false;
            egui::Window::new("删除房间")
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(format!("确定从列表删除 {name} 吗？"));
                    ui.label(
                        egui::RichText::new("只删除房间条目，已经录好的文件不会被删。")
                            .small()
                            .color(self.th.muted),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .button(egui::RichText::new("删除").color(self.th.bad))
                            .clicked()
                        {
                            confirm = true;
                        }
                        if ui.button("取消").clicked() {
                            cancel = true;
                        }
                    });
                });
            if cancel {
                open = false;
            }
            if confirm {
                self.act(&key, "delete");
                self.pending_delete = None;
            } else if !open {
                self.pending_delete = None;
            }
        }

        if self.confirm_auto_on {
            let mut open = true;
            let mut cancel = false;
            let mut confirm = false;
            egui::Window::new("开启自动录制")
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label("把所有房间的「开播自动录制」打开？之后这些房间一开播就会自动录制。");
                    ui.horizontal(|ui| {
                        if ui.button("全部开启").clicked() {
                            confirm = true;
                        }
                        if ui.button("取消").clicked() {
                            cancel = true;
                        }
                    });
                });
            if cancel {
                open = false;
            }
            if confirm {
                self.batch("auto_on");
                self.confirm_auto_on = false;
            } else if !open {
                self.confirm_auto_on = false;
            }
        }

        if self.confirm_auto_off {
            let mut open = true;
            let mut cancel = false;
            let mut confirm = false;
            egui::Window::new("关闭自动录制")
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label("把所有房间的「开播自动录制」关掉？之后开播不会自动开始录制。");
                    ui.horizontal(|ui| {
                        if ui.button("全部关闭").clicked() {
                            confirm = true;
                        }
                        if ui.button("取消").clicked() {
                            cancel = true;
                        }
                    });
                });
            if cancel {
                open = false;
            }
            if confirm {
                self.batch("auto_off");
                self.confirm_auto_off = false;
            } else if !open {
                self.confirm_auto_off = false;
            }
        }
    }
}
