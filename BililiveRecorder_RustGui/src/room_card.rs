//! 房间卡片：图标、码率曲线、按钮状态机。
use crate::App;
use crate::api::Room;
use crate::launcher;
use crate::port_of;
use crate::series::Series;
use crate::util::{DEFAULT_PORT, fmt_finite, now_secs};
use crate::widgets::*;
use eframe::egui;
use std::time::{Duration, Instant};

impl App {
    pub(crate) fn render_empty_hint(&mut self, ui: &mut egui::Ui) {
        use launcher::CoreState;
        let data_dir = self.data_dir();
        let can_retry = matches!(
            self.launcher.state,
            CoreState::NotFound(_) | CoreState::Failed(_)
        );
        ui.add_space(12.0);
        match &self.launcher.state {
            CoreState::NotFound(msg) | CoreState::Failed(msg) => {
                ui.colored_label(self.th.bad, msg);
                ui.label(weak_text(
                    &self.th,
                    &format!("录制核心会读取：{}", self.core_config_file().display()),
                ));
                ui.label(weak_text(
                    &self.th,
                    &format!("录制文件保存到：{}", self.work_dir().display()),
                ));
                if self.launcher.log_path.is_some() {
                    ui.label(weak_text(
                        &self.th,
                        &format!("运行日志：{}", self.cli_log_file().display()),
                    ));
                }
            }
            CoreState::Disabled => {
                ui.label("未连接录制核心。到「设置」里开启自动启动，或手动运行 CLI：");
                ui.label(
                    egui::RichText::new(format!(
                        "BililiveRecorder.Cli run --bind {} <工作目录>",
                        port_of(&self.cfg.base_url).unwrap_or(DEFAULT_PORT)
                    ))
                    .monospace()
                    .small(),
                );
            }
            _ => {
                if let Some(e) = &self.poll_error {
                    ui.colored_label(self.th.bad, format!("拉取房间列表失败：{e}"));
                    ui.label(weak_text(
                        &self.th,
                        &format!("详见 {}", self.gui_log_file().display()),
                    ));
                } else {
                    ui.label("还没有房间，在上方输入房间号后点「添加」。");
                }
            }
        }
        if can_retry {
            ui.horizontal(|ui| {
                if ui.button("重试").clicked() {
                    self.launcher.reset();
                }
                if ui.button("打开数据目录").clicked() {
                    let _ = std::fs::create_dir_all(&data_dir);
                    match launcher::open_with_default(&data_dir) {
                        Ok(()) => self.status = format!("已打开 {}", data_dir.display()),
                        Err(e) => self.status = e,
                    }
                }
            });
        }
    }

    pub(crate) fn render_room_card(&mut self, ui: &mut egui::Ui, room: &Room) {
        let key = room.key();
        // 固定高度：录不录制卡片都一样高，折线区吃掉剩余高度
        const CARD_H: f32 = 190.0;
        const WINDOW_SECS: f64 = 50.0;
        let card = egui::Frame::new()
            .fill(self.th.card)
            .stroke(egui::Stroke::new(0.5, self.th.line))
            .corner_radius(12.0)
            .inner_margin(egui::Margin::symmetric(14, 12))
            .shadow(self.th.card_shadow);

        card.show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_height(CARD_H);

            // Header：左「名字 + 状态」/ 右「按钮组」，定宽分栏，互不挤压
            ui.horizontal(|ui| {
                ui.set_height(28.0);
                let btns_w = 178.0;
                let left_w = (ui.available_width() - btns_w).max(70.0);
                // 录制中会多一个「弹幕」药丸，名字让出这块宽度，避免挤压
                let pills_w = if room.recording { 132.0 } else { 88.0 };
                let name_w = (left_w - pills_w).max(30.0);

                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, 28.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        // 名字单独占一格再截断：以前把 set_max_width 打在整个横向布局上，
                        // 后面的两个药丸会挤进同一段宽度里叠在一起
                        ui.allocate_ui_with_layout(
                            egui::vec2(name_w, 26.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_max_width(name_w);
                                let name = ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(room.display_name())
                                            .size(15.0)
                                            .strong()
                                            .color(self.th.text),
                                    )
                                    .truncate(),
                                );
                                name.on_hover_text(format!(
                                    "{} · 房间 {}",
                                    room.display_area(),
                                    room.room_id
                                ));
                            },
                        );
                        self.status_pill(ui, room);
                        self.dm_pill(ui, room);
                    },
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.spacing_mut().button_padding = egui::vec2(7.0, 2.0);
                    ui.menu_button(egui::RichText::new("…").size(13.0), |ui| {
                        if ui.button("房间设置…").clicked() {
                            let r = room.clone();
                            self.open_room_settings(&r);
                            ui.close_menu();
                        }
                        if ui.button("打开直播间").clicked() {
                            let url = format!("https://live.bilibili.com/{}", room.room_id);
                            match launcher::open_url(&url) {
                                Ok(()) => self.status = format!("已打开 {url}"),
                                Err(e) => self.status = e,
                            }
                            ui.close_menu();
                        }
                        if ui.button("复制房间号").clicked() {
                            ui.ctx().copy_text(room.room_id.to_string());
                            self.status = "已复制房间号".into();
                            ui.close_menu();
                        }
                        if ui.button("复制标题").clicked() {
                            ui.ctx().copy_text(room.display_title().to_string());
                            self.status = "已复制标题".into();
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui.button("刷新房间信息").clicked() {
                            self.act(&key, "refresh");
                            ui.close_menu();
                        }
                        if ui.button("切片").clicked() {
                            self.act(&key, "split");
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui
                            .button(egui::RichText::new("删除房间").color(self.th.bad))
                            .clicked()
                        {
                            self.pending_delete = Some((
                                key.clone(),
                                format!("{}({})", room.display_name(), room.room_id),
                            ));
                            ui.close_menu();
                        }
                    });

                    let play = card_ghost_btn(ui, "▶ 播放", 56.0, 11.0, &self.th, room.recording);
                    if play.on_hover_text("播放正在录的文件").clicked() && room.recording {
                        let r = room.clone();
                        self.play_current(&r);
                    }

                    let tip = if room.recording {
                        "停止录制"
                    } else {
                        "开始录制"
                    };
                    if card_rec_btn(ui, room.recording, &self.th)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        self.act(&key, if room.recording { "stop" } else { "start" });
                    }

                    // 自动录制：图标开关
                    if card_icon_btn(
                        ui,
                        "🎥",
                        room.auto_record,
                        &self.th,
                        true,
                        self.auto_icon.as_ref(),
                    )
                    .on_hover_text("自动录制：开播就录")
                    .clicked()
                    {
                        self.toggle_auto(room, !room.auto_record);
                    }
                });
            });

            // 第二行：直播标题（房间号/分区收进名字的悬停提示里，不再单占一行）
            ui.add_space(2.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 16.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    if self.show_meta {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(room.display_title())
                                    .size(11.5)
                                    .color(self.th.muted),
                            )
                            .truncate(),
                        );
                    }
                },
            );

            // 指标行：26px 数字 + 单位 + 写入，右侧图例；整行定宽占位
            ui.add_space(2.0);
            let mbps = room.io_stats.network_mbps;
            let full_w = ui.available_width();
            ui.allocate_ui_with_layout(
                egui::vec2(full_w, 30.0),
                egui::Layout::left_to_right(egui::Align::Max),
                |ui| {
                    ui.set_width(full_w);
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.add(egui::Label::new(
                        egui::RichText::new(fmt_finite(mbps, 2))
                            .size(26.0)
                            .strong()
                            .color(if room.recording {
                                self.th.up_soft
                            } else {
                                self.th.text
                            }),
                    ));
                    ui.label(egui::RichText::new("Mbps").size(11.5).color(self.th.muted));
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(format!("写入 {:.2} MB/s", room.io_stats.disk_mbps))
                            .size(11.0)
                            .color(self.th.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Max), |ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        ui.label(
                            egui::RichText::new(format!("MA{}", self.cfg.ma_long))
                                .size(10.0)
                                .color(self.th.muted),
                        );
                        ui.label(egui::RichText::new("━").size(10.0).color(self.th.long));
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(format!("MA{}", self.cfg.ma_short))
                                .size(10.0)
                                .color(self.th.muted),
                        );
                        ui.label(egui::RichText::new("━").size(10.0).color(self.th.short));
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("码率").size(10.0).color(self.th.muted));
                        ui.label(egui::RichText::new("━").size(10.0).color(self.th.up));
                    });
                },
            );

            // 折线行：占满宽度，吃掉剩余高度（空闲也占位，画一条贴底红线）
            ui.add_space(4.0);
            let s = self
                .series
                .get(&key)
                .cloned()
                .unwrap_or_else(|| Series::new(self.cfg.max_points));
            let recording = room.recording;
            let now = now_secs();
            // 只有正在录时右端才跟着墙钟走；闲置时钉在最后一个样本上。
            // 原来恒等于 now，闲着也每帧左滑 —— 屏幕在动，其实一个字节都没来。
            let x1 = if recording {
                now
            } else {
                s.last_time().map(|t| t.min(now)).unwrap_or(now)
            };
            let (x0, x1) = (x1 - WINDOW_SECS, x1);
            // Y 轴自适应：按峰值取整齐刻度（4 等分），下限 2，不设上限
            let peak = s.stats().1;
            let raw = (peak * 1.15 / 4.0).max(0.25);
            let mag = 10f64.powf(raw.log10().floor());
            let n = raw / mag;
            let nice = if n <= 1.0 {
                1.0
            } else if n <= 2.0 {
                2.0
            } else if n <= 2.5 {
                2.5
            } else if n <= 5.0 {
                5.0
            } else {
                10.0
            };
            let mut step = nice * mag;
            if step * 4.0 < 2.0 {
                step = 0.5;
            }
            let y_max = step * 4.0;
            let th = self.th.clone();
            let (ma_short, ma_long) = (self.cfg.ma_short, self.cfg.ma_long);
            let chart_h = ui.available_height().max(56.0);

            // 手绘折线：网格和刻度都自己画，宽度严格等于卡片内容宽，不受容器游标影响
            let (rect, chart_resp) =
                ui.allocate_exact_size(egui::vec2(full_w, chart_h), egui::Sense::hover());
            self.draw_sparkline(ui, rect, &s, recording, x0, x1, y_max, ma_short, ma_long);
            let response = Some(chart_resp);

            if let Some(response) = response {
                if recording && response.hovered() {
                    let tip_pos = response.hover_pos().unwrap_or(response.rect.center());
                    let (avg, max, min) = s.stats();
                    let (ma_s, ma_l) = (self.ma_last(&s, ma_short), self.ma_last(&s, ma_long));
                    egui::show_tooltip_at(
                        ui.ctx(),
                        ui.layer_id(),
                        egui::Id::new(("spark_tip", &key)),
                        tip_pos,
                        |ui| {
                            ui.label(egui::RichText::new("码率详情").strong());
                            ui.label(format!("当前 {:.2} Mbps", mbps));
                            let min_txt = if min.is_finite() {
                                format!("{min:.2}")
                            } else {
                                "—".to_string()
                            };
                            ui.label(format!("均值 {avg:.2} / 峰值 {max:.2} / 谷值 {min_txt}"));
                            ui.colored_label(th.short, format!("MA{ma_short} {ma_s:.2}"));
                            ui.colored_label(th.long, format!("MA{ma_long} {ma_l:.2}"));
                            ui.label(format!(
                                "写入 {:.2} MB/s · 总写入 {:.1} MB",
                                room.io_stats.disk_mbps,
                                room.recording_stats.total_output_bytes as f64 / 1048576.0
                            ));
                        },
                    );
                }
            }
        });
    }

    /// 切换某个房间的自动录制（改完立刻重新拉一次列表，让卡片状态跟上）
    pub(crate) fn toggle_auto(&mut self, room: &Room, on: bool) {
        self.status = match self.client.set_auto_record(room.room_id, on) {
            Ok(()) => format!(
                "{}：自动录制已{}",
                room.display_name(),
                if on { "开启" } else { "关闭" }
            ),
            Err(e) => format!("切换自动录制失败：{e}"),
        };
        self.last_poll = Instant::now() - Duration::from_secs(10);
    }

    /// 状态胶囊：录制中 / 直播中 / 空闲
    /// 圆角小药丸：高 26、圆角 6、1px 描边，文字居中。状态和弹幕徽标共用。
    fn pill(&self, ui: &mut egui::Ui, text: &str, color: egui::Color32) {
        let text_color = self.th.text;
        let font = egui::FontId::proportional(9.5);
        let galley = ui
            .painter()
            .layout_no_wrap(text.to_string(), font, text_color);
        let w = galley.size().x + 14.0;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 26.0), egui::Sense::hover());
        let p = ui.painter();
        p.rect(
            rect,
            egui::CornerRadius::same(6),
            self.th.pill,
            egui::Stroke::new(1.0, color.gamma_multiply(0.55)),
            egui::StrokeKind::Inside,
        );
        let pos = rect.center() - galley.size() / 2.0;
        p.galley(pos, galley, text_color);
    }

    pub(crate) fn status_pill(&self, ui: &mut egui::Ui, room: &Room) {
        let (text, color) = if room.recording {
            ("● 录制中", self.th.up)
        } else if room.streaming && !room.auto_record_for_this_session {
            // 直播中但这一场被手动停了：自动录制还开着，下一场照样会录
            ("⏹ 本场已停", self.th.muted)
        } else if room.streaming {
            ("○ 直播中", self.th.warn)
        } else if room.auto_record {
            // 已经点了开始、正等开播：显示成「空闲」会让人以为按钮没反应
            ("◔ 等待开播", self.th.muted)
        } else {
            ("空闲", self.th.muted)
        };
        self.pill(ui, text, color);
    }

    /// 弹幕连接状态：只在录制中出现。闲置房间不显示，省得一排灰点看不出重点。
    pub(crate) fn dm_pill(&self, ui: &mut egui::Ui, room: &Room) {
        if !room.recording {
            return;
        }
        let (text, color) = if room.danmaku_connected {
            ("弹幕 ●", self.th.ok)
        } else {
            ("弹幕 ○", self.th.muted)
        };
        self.pill(ui, text, color);
    }
}
