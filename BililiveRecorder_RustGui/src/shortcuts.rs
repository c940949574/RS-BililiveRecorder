//! 界面缩放与全局快捷键。
//!
//! 基准是「系统缩放之后」的像素密度：150% 缩放下 `pixels_per_point` 就是 1.5，
//! `uiZoom = 100%` 表示保持 1.5 不变，110% 表示 1.65。
//! 这要求进程先声明 Per-Monitor DPI 感知（见 `dpi.rs`），
//! 否则 winit 只会报 1.0，界面会被系统当位图拉伸，字是糊的，也没有 1.5 可乘。
//!
//! Ctrl + / Ctrl - / Ctrl 0、Ctrl + 滚轮、工具栏菜单、设置里的按钮都走 `set_zoom`，
//! 值存进 gui-settings.json 的 `uiZoom`，下次启动恢复。
//!
//! 其余快捷键只在没有控件吃键盘时生效，避免和「添加房间」「搜索」输入框抢键。

use crate::App;
use crate::widgets::weak_text;
use eframe::egui;
use std::time::Duration;

/// 缩放档位（工具栏菜单里列的）
const ZOOM_STEPS: [f32; 7] = [0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 2.0];
/// 快捷键 / 按钮的单步幅度
const ZOOM_STEP: f32 = 0.1;

impl App {
    /// 缩放值规整：留两位小数，夹在 70%~200%
    pub(crate) fn clamp_zoom(z: f32) -> f32 {
        ((z.clamp(0.7, 2.0) * 100.0).round() / 100.0).clamp(0.7, 2.0)
    }

    /// 应用界面缩放：Ctrl +/-/0、Ctrl + 滚轮、工具栏菜单、设置按钮都走这里
    pub(crate) fn set_zoom(&mut self, ctx: &egui::Context, z: f32) {
        let z = Self::clamp_zoom(z);
        if (self.cfg.ui_zoom - z).abs() < 0.001 {
            return;
        }
        let cur = ctx.pixels_per_point();
        let old = self.cfg.ui_zoom.max(0.01);
        // 基准 = 当前密度 ÷ 当前界面缩放。换过屏、改过系统缩放时这里会自然纠正
        if self.zoom_base <= 0.0 || (cur - self.zoom_base * old).abs() > 0.05 {
            self.zoom_base = cur / old;
        }
        self.cfg.ui_zoom = z;
        ctx.set_pixels_per_point(self.zoom_base * z);
        self.status = format!("界面缩放 {}%", (z * 100.0).round() as i32);
        if let Err(e) = self.save_settings() {
            self.gui_log(&format!("保存缩放设置失败：{e}"));
        }
    }

    /// 启动后恢复上次的 uiZoom。
    /// 不能每帧强行写 pixels_per_point：eframe 要到窗口建好之后才把系统缩放（150%）
    /// 填进来，太早写会把 1.5 压成 1.0，整个界面就变小了。所以等一会儿再动手。
    fn restore_zoom(&mut self, ctx: &egui::Context) {
        if !self.zoom_restore || self.started.elapsed() < Duration::from_millis(700) {
            return;
        }
        self.zoom_restore = false;
        let density = ctx.pixels_per_point();
        self.zoom_base = density;
        let logical = ctx.screen_rect().size();
        self.gui_log(&format!(
            "界面像素密度 {density:.2}，界面缩放 {:.0}%，系统缩放 {:.0}%，窗口 {:.0}×{:.0}（逻辑）",
            self.cfg.ui_zoom * 100.0,
            crate::dpi::system_scale() * 100.0,
            logical.x,
            logical.y
        ));
        if (self.cfg.ui_zoom - 1.0).abs() > 0.001 {
            ctx.set_pixels_per_point(density * Self::clamp_zoom(self.cfg.ui_zoom));
        }
    }

    /// 把窗口尺寸拉回「目标逻辑尺寸」；只做几次，收敛不了就放手（不跟用户抢窗口）
    fn fix_window_size(&mut self, ctx: &egui::Context) {
        if self.size_fix == 0 {
            return;
        }
        // 缩放要下一帧才真正生效，密度没稳定之前量出来的尺寸会误导
        let target_ppp = self.zoom_base * Self::clamp_zoom(self.cfg.ui_zoom);
        if (ctx.pixels_per_point() - target_ppp).abs() > 0.01 {
            return;
        }
        let want = crate::dpi::initial_inner_size(self.cfg.ui_zoom);
        let now = ctx.screen_rect().size();
        if (now.x - want[0]).abs() <= 40.0 && (now.y - want[1]).abs() <= 40.0 {
            self.size_fix = 0;
            return;
        }
        // InnerSize 走 eframe 会被系统密度再折一次，高缩放下等于没动；
        // 直接按物理像素改窗口，尺寸才准（1920×1080 那种屏上也不会超）
        let ppp = target_ppp.max(1.0);
        let px = egui::vec2(want[0] * ppp, want[1] * ppp);
        let ok = crate::dpi::resize_main_window(px.x.round() as i32, px.y.round() as i32);
        self.size_fix -= 1;
        self.gui_log(&format!(
            "窗口尺寸修正为 {:.0}×{:.0}（逻辑 / {:.0}×{:.0} 物理，{}），原来是 {:.0}×{:.0}",
            want[0],
            want[1],
            px.x,
            px.y,
            if ok {
                "已执行"
            } else {
                "接口没找到窗口"
            },
            now.x,
            now.y
        ));
    }

    /// 窗口被拖到另一块屏（或系统缩放被改）时，密度会变，
    /// 这里按「新密度 × 界面缩放」重算，避免在一个屏上设的缩放带到另一个屏就错位。
    fn sync_zoom(&mut self, ctx: &egui::Context) {
        if self.zoom_restore || self.zoom_base <= 0.0 {
            return;
        }
        let cur = ctx.pixels_per_point();
        let target = self.zoom_base * Self::clamp_zoom(self.cfg.ui_zoom);
        if (cur - target).abs() <= 0.05 {
            return;
        }
        // cur 变了说明换了屏：它就是这块屏的系统密度，直接当新基准
        self.zoom_base = cur;
        ctx.set_pixels_per_point(cur * Self::clamp_zoom(self.cfg.ui_zoom));
    }

    /// 全局快捷键。缩放不受输入框影响，其余键在打字时不抢。
    pub(crate) fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        self.restore_zoom(ctx);
        self.sync_zoom(ctx);
        self.fix_window_size(ctx);

        let cmd = egui::Modifiers {
            command: true,
            ..Default::default()
        };
        let none = egui::Modifiers::default();

        let (zin, zout, zreset) = ctx.input_mut(|i| {
            // Windows 上 Ctrl+= 报 Equals、Ctrl+Shift+= 才是 Plus，两个都认
            let zin = i.consume_key(cmd, egui::Key::Plus) || i.consume_key(cmd, egui::Key::Equals);
            let zout = i.consume_key(cmd, egui::Key::Minus);
            let zreset = i.consume_key(cmd, egui::Key::Num0);
            (zin, zout, zreset)
        });
        if zreset {
            self.set_zoom(ctx, 1.0);
        } else if zin {
            self.set_zoom(ctx, self.cfg.ui_zoom + ZOOM_STEP);
        } else if zout {
            self.set_zoom(ctx, self.cfg.ui_zoom - ZOOM_STEP);
        } else {
            // Ctrl + 滚轮：和浏览器、编辑器一个习惯
            let zd = ctx.input(|i| i.zoom_delta());
            if (zd - 1.0).abs() > 0.001 {
                self.set_zoom(ctx, self.cfg.ui_zoom * zd);
            }
        }

        if ctx.wants_keyboard_input() || self.shutting_down {
            return;
        }

        // 批量操作（开始/停止/自动录制）一律用 Alt 组合：
        // Ctrl+A、Ctrl+S 是「全选、保存」这种系统级习惯键，之前用它们当批量开关，
        // 手一快就把所有房间的自动录制全打开了，不能再这么绑。
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        let (stop, start, auto_off, auto_on, refresh, find, settings, logs) = ctx.input_mut(|i| {
            let stop = i.consume_key(alt, egui::Key::Num2);
            let start = i.consume_key(alt, egui::Key::Num1);
            let auto_off = i.consume_key(alt, egui::Key::Num4);
            let auto_on = i.consume_key(alt, egui::Key::Num3);
            let refresh = i.consume_key(none, egui::Key::F5) || i.consume_key(cmd, egui::Key::R);
            let find = i.consume_key(cmd, egui::Key::F);
            let settings = i.consume_key(cmd, egui::Key::Comma);
            let logs = i.consume_key(cmd, egui::Key::L);
            (
                stop, start, auto_off, auto_on, refresh, find, settings, logs,
            )
        });

        if refresh {
            self.batch("refresh_all");
        }
        if start {
            self.batch("start_all");
        }
        if stop {
            self.batch("stop_all");
        }
        if auto_on {
            self.confirm_auto_on = true;
        }
        if auto_off {
            self.confirm_auto_off = true;
        }
        if find {
            ctx.memory_mut(|m| m.request_focus(egui::Id::new("rs_search_box")));
        }
        if settings {
            self.show_settings = !self.show_settings;
        }
        if logs {
            self.show_logs = !self.show_logs;
            if self.show_logs {
                if let Ok(l) = self.client.fetch_logs() {
                    self.logs = l;
                }
            }
        }
    }

    /// 工具栏右侧的缩放菜单，按钮上直接显示当前百分比
    pub(crate) fn render_zoom_menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let cur_zoom = self.cfg.ui_zoom;
        let resp = ui.menu_button(format!("{}%", (cur_zoom * 100.0).round() as i32), |ui| {
            ui.label(weak_text(&self.th, "界面缩放（只影响界面，不改窗口）"));
            ui.label(weak_text(
                &self.th,
                &format!(
                    "系统缩放 {:.0}% × 界面 {:.0}% = 实际 {:.0}%",
                    crate::dpi::system_scale() * 100.0,
                    cur_zoom * 100.0,
                    crate::dpi::system_scale() * cur_zoom * 100.0
                ),
            ));
            ui.separator();
            for z in ZOOM_STEPS {
                let cur = (cur_zoom - z).abs() < 0.005;
                if ui
                    .selectable_label(cur, format!("{}%", (z * 100.0).round() as i32))
                    .clicked()
                {
                    self.set_zoom(&ctx, z);
                }
            }
            ui.separator();
            if ui.button("放大   Ctrl +").clicked() {
                self.set_zoom(&ctx, cur_zoom + ZOOM_STEP);
            }
            if ui.button("缩小   Ctrl -").clicked() {
                self.set_zoom(&ctx, cur_zoom - ZOOM_STEP);
            }
            if ui.button("重置   Ctrl 0").clicked() {
                self.set_zoom(&ctx, 1.0);
            }
        });
        resp.response
            .on_hover_text(format!(
                "界面缩放：Ctrl + / Ctrl - / Ctrl 0，或 Ctrl + 滚轮\n实际放大 = 系统缩放 {:.0}% × 界面 {:.0}%",
                crate::dpi::system_scale() * 100.0,
                cur_zoom * 100.0
            ));
    }

    /// 设置 → 连接与界面 里的缩放那一行
    pub(crate) fn render_zoom_row(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let cur = self.cfg.ui_zoom;
            if ui.button("－").on_hover_text("缩小 5%（Ctrl -）").clicked() {
                self.set_zoom(ui.ctx(), cur - 0.05);
            }
            ui.label(format!("{}%", (self.cfg.ui_zoom * 100.0).round() as i32));
            if ui.button("＋").on_hover_text("放大 5%（Ctrl +）").clicked() {
                self.set_zoom(ui.ctx(), cur + 0.05);
            }
            if ui.button("重置 100%").on_hover_text("Ctrl 0").clicked() {
                self.set_zoom(ui.ctx(), 1.0);
            }
            ui.label(weak_text(
                &self.th,
                &format!(
                    "70%～200%，只影响界面，不改窗口大小；系统缩放 {:.0}% × 界面 {:.0}%",
                    crate::dpi::system_scale() * 100.0,
                    self.cfg.ui_zoom * 100.0
                ),
            ));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_is_clamped_and_rounded() {
        assert_eq!(App::clamp_zoom(1.0), 1.0);
        assert_eq!(App::clamp_zoom(1.234), 1.23);
        assert_eq!(App::clamp_zoom(0.1), 0.7);
        assert_eq!(App::clamp_zoom(9.0), 2.0);
        // 滚轮连续微调不会来回跳
        assert_eq!(App::clamp_zoom(1.004), 1.0);
        assert_eq!(App::clamp_zoom(1.006), 1.01);
    }
}
