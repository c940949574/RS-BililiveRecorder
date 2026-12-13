//! 房间区（主区域）。从 main.rs 的 `update()` 里搬出来。
//!
//! 结构自上而下：
//! 1. 添加房间 + 搜索 / 排序 / 筛选
//! 2. 批量按钮 + 计数
//! 3. 自适应网格的房间卡片（每格最小 360px，最多 4 列）
//!
//! 网格用逐行 `horizontal_top` 排布而不是 `egui::Grid`：Grid 会在首行先留一行空高，
//! 导致工具栏和第一行卡片之间凭空多出一条空白。

use crate::App;
use crate::widgets::weak_text;
use eframe::egui;
use std::time::{Duration, Instant};

impl App {
    pub(crate) fn render_room_area(&mut self, ui: &mut egui::Ui) {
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
                    .id(egui::Id::new("rs_search_box"))
                    .hint_text("标题 / 主播 / 房间号"),
            )
            .on_hover_text("Ctrl+F 直接跳到这里");
            egui::ComboBox::from_id_salt("sort_mode")
                .selected_text(match self.sort_mode {
                    1 => "按房间号",
                    2 => "按状态",
                    _ => "默认顺序",
                })
                .width(96.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.sort_mode, 0, "默认顺序");
                    ui.selectable_value(&mut self.sort_mode, 1, "按房间号");
                    ui.selectable_value(&mut self.sort_mode, 2, "按状态");
                });
            egui::ComboBox::from_id_salt("filter_mode")
                .selected_text(match self.filter {
                    1 => "录制中",
                    2 => "直播中",
                    3 => "空闲",
                    _ => "全部",
                })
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
            if ui.small_button("刷新全部").clicked() {
                self.batch("refresh_all");
            }
            if ui.small_button("全部开始").clicked() {
                self.batch("start_all");
            }
            if ui.small_button("全部停止").clicked() {
                self.batch("stop_all");
            }
            if ui.small_button("自动录制全开").clicked() {
                self.batch("auto_on");
            }
            if ui.small_button("自动录制全关").clicked() {
                self.confirm_auto_off = true;
            }
            let shown = self.visible_rooms().len();
            ui.label(weak_text(
                &self.th,
                &format!("显示 {shown} / 共 {}", self.rooms.len()),
            ));
        });

        ui.separator();
        self.render_room_grid(ui);
    }

    fn render_room_grid(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            let rooms = self.visible_rooms();
            let avail = ui.available_width();
            let gap = 10.0;
            let cols = grid_cols(avail);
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
    }
}

/// 按可用宽度算列数，规则与界面一致（抽出来方便单测）
pub fn grid_cols(avail: f32) -> usize {
    ((avail / 360.0).floor() as usize).clamp(1, 4)
}

#[cfg(test)]
mod tests {
    use super::grid_cols;

    #[test]
    fn grid_cols_scales_with_width() {
        assert_eq!(grid_cols(0.0), 1);
        assert_eq!(grid_cols(400.0), 1);
        assert_eq!(grid_cols(720.0), 2);
        assert_eq!(grid_cols(1100.0), 3);
        assert_eq!(grid_cols(2400.0), 4);
        assert_eq!(grid_cols(9999.0), 4);
    }
}
