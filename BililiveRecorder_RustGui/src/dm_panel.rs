//! 播放器右侧的弹幕评论栏：带时间戳的弹幕列表，点一条就跳到那一刻。
//!
//! 单独一个文件：`player.rs` 已经够长，这里只依赖 `DmTrack` 和当前进度。
//! 面板背景用的是和底部控制条同一个不透明度（`player_overlay_alpha`），
//! 两处叠在一起看着才是一套东西。

use eframe::egui;

use crate::dm_overlay::DmTrack;

/// 列表往回看多久的弹幕：5 分钟够看清刚聊了什么，又不至于一次排几百行
const SPAN: f64 = 300.0;

/// 面板宽度：跟着窗口宽走，但别窄到读不了、也别宽到把画面糊死
pub(crate) fn width_for(rect: egui::Rect) -> f32 {
    (rect.width() * 0.28)
        .clamp(180.0, 320.0)
        .min((rect.width() * 0.6).max(60.0))
}

/// `12.4` → `"00:12"`，超过一小时才是 `h:mm:ss`
pub(crate) fn stamp(t: f64) -> String {
    let s = t.max(0.0) as u64;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m:02}:{sec:02}")
    }
}

/// 画面板要用到的东西，都借出去，闭合时不复制弹幕
pub(crate) struct View<'a> {
    pub track: &'a DmTrack,
    pub played: f64,
    /// 和底栏共用的不透明度
    pub alpha: f32,
    /// 出现动画的进度（0–1）
    pub vis: f32,
}

/// 画在 `rect` 右边缘，从 `top` 到 `bottom`。返回被点中的秒数（需要 seek 时）。
pub(crate) fn draw(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    top: f32,
    bottom: f32,
    v: &View,
) -> Option<f64> {
    if v.vis <= 0.002 {
        return None;
    }
    let w = width_for(rect);
    // 淡入时从右边滑进来一点，别硬闪
    let slide = (1.0 - v.vis) * 12.0;
    let panel = egui::Rect::from_min_max(
        egui::pos2(rect.right() - 6.0 - w + slide, top),
        egui::pos2(rect.right() - 6.0 + slide, bottom),
    );
    if panel.width() < 60.0 || panel.height() < 40.0 {
        return None;
    }

    let a = (v.alpha.clamp(0.0, 1.0) * 255.0 * v.vis) as u8;
    ui.painter()
        .rect_filled(panel, 6.0, egui::Color32::from_black_alpha(a));

    // 时间窗和 `draw_danmaku` 一个标尺：都是相对本片开头，边录边播自动对齐
    let items = v.track.window((v.played - SPAN).max(0.0), v.played);
    let seek = ui
        .scope_builder(egui::UiBuilder::new().max_rect(panel.shrink(8.0)), |ui| {
            ui.set_clip_rect(panel.shrink(3.0));
            ui.multiply_opacity(v.vis);
            let mut seek = None;

            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("弹幕评论")
                        .size(12.0)
                        .strong()
                        .color(egui::Color32::from_gray(236)),
                );
                ui.label(
                    egui::RichText::new(format!("最近 {} 条", items.len()))
                        .size(11.0)
                        .color(egui::Color32::from_gray(158)),
                );
            });
            ui.separator();

            egui::ScrollArea::vertical()
                .id_salt("rs_dm_panel_scroll")
                .auto_shrink([false, false])
                .stick_to_bottom(v.vis > 0.9)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    if items.is_empty() {
                        ui.label(
                            egui::RichText::new("这一段还没有弹幕")
                                .size(12.0)
                                .color(egui::Color32::from_gray(150)),
                        );
                    }
                    for (n, it) in items.iter().enumerate() {
                        // 正在播的这一秒旁边点一个标记，滚到哪儿了一眼能看出来
                        let live = (it.t - v.played).abs() < 1.5;
                        let row = ui.horizontal(|ui| {
                            if live {
                                ui.label(
                                    egui::RichText::new("▶")
                                        .size(9.0)
                                        .color(ui.visuals().selection.stroke.color),
                                );
                            }
                            ui.label(
                                egui::RichText::new(stamp(it.t))
                                    .monospace()
                                    .size(11.0)
                                    .color(egui::Color32::from_gray(148)),
                            );
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&it.text).size(12.5).color(it.color),
                                )
                                .wrap(),
                            );
                        });
                        let r = ui
                            .interact(
                                row.response.rect,
                                egui::Id::new(("rs_dm_row", n)),
                                egui::Sense::click(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("点一下跳到这条弹幕");
                        if r.clicked() {
                            seek = Some(it.t);
                        }
                    }
                });

            seek
        })
        .inner;

    seek
}

#[cfg(test)]
mod tests {
    use super::{View, draw, stamp, width_for};
    use crate::dm_overlay::DmTrack;
    use eframe::egui;

    fn track_with(tag: &str, xml: &str) -> (std::path::PathBuf, DmTrack) {
        let dir = std::env::temp_dir().join(format!("rs_dm_panel_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.xml");
        std::fs::write(&p, xml).unwrap();
        let mut t = DmTrack::new();
        t.sync(&p);
        t.pump_now();
        (dir, t)
    }

    fn texts(shapes: &[egui::epaint::ClippedShape], out: &mut Vec<(String, egui::Pos2)>) {
        fn walk(s: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match s {
                egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.pos)),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        shapes.iter().for_each(|cs| walk(&cs.shape, out));
    }

    /// 列表要真画出「弹幕评论」标题和 mm:ss 时间戳，点一行要能拿到那条的时间
    #[test]
    fn panel_shows_time_stamps_and_row_click_seeks() {
        let (_dir, track) = track_with(
            "click",
            "<i>\n  <d p=\"11.2,4,25,16777215,0,0,u,0\" user=\"a\">甲条</d>\n  <d p=\"12.9,1,25,16777215,0,0,u,0\" user=\"b\">乙条</d>\n</i>\n",
        );
        assert_eq!(track.len(), 2, "测试素材没读进来");

        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 500.0));
        let mut got = None;
        let mut seen: Vec<(String, egui::Pos2)> = Vec::new();

        // 第一帧：不点，只量出各行的位置
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let v = View {
                        track: &track,
                        played: 12.0,
                        alpha: 0.70,
                        vis: 1.0,
                    };
                    got = draw(ui, ui.available_rect_before_wrap(), 6.0, 492.0, &v);
                });
            },
        );
        assert!(got.is_none(), "没点也返回了 seek：{got:?}");
        texts(&out.shapes, &mut seen);
        assert!(
            seen.iter().any(|(t, _)| t == "弹幕评论"),
            "标题没画出来，面板分支没跑到：{:?}",
            seen.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>()
        );
        assert!(seen.iter().any(|(t, _)| t == "00:11"), "没有 mm:ss 时间戳");
        assert!(seen.iter().any(|(t, _)| t == "甲条"), "弹幕正文没进列表");

        // 点第一行：位置取时间戳那一行的左边一点
        let y = seen
            .iter()
            .find(|(t, _)| t == "00:11")
            .map(|(_, p)| p.y + 5.0)
            .expect("没有 00:11");
        let x = seen
            .iter()
            .find(|(t, _)| t == "弹幕评论")
            .map(|(_, p)| p.x + 24.0)
            .expect("没有标题");
        let pos = egui::pos2(x, y);

        // 按下
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::default(),
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let v = View {
                        track: &track,
                        played: 12.0,
                        alpha: 0.70,
                        vis: 1.0,
                    };
                    got = draw(ui, ui.available_rect_before_wrap(), 6.0, 492.0, &v);
                });
            },
        );
        // 松开 = 一次点击
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let v = View {
                        track: &track,
                        played: 12.0,
                        alpha: 0.70,
                        vis: 1.0,
                    };
                    got = draw(ui, ui.available_rect_before_wrap(), 6.0, 492.0, &v);
                });
            },
        );
        let at = got.expect("点了一行却没有 seek");
        assert!((at - 11.2).abs() < 0.01, "跳到的时间不对：{at}");
    }

    /// 收起状态（vis≈0）什么都不画，也别返回 seek
    #[test]
    fn hidden_panel_draws_nothing() {
        let (_dir, track) = track_with(
            "hidden",
            "<i>\n  <d p=\"1.0,1,25,16777215,0,0,u,0\" user=\"a\">不该出现</d>\n</i>\n",
        );
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 500.0));
        let mut got = None;
        let mut seen: Vec<(String, egui::Pos2)> = Vec::new();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let v = View {
                        track: &track,
                        played: 2.0,
                        alpha: 0.70,
                        vis: 0.0,
                    };
                    got = draw(ui, ui.available_rect_before_wrap(), 6.0, 492.0, &v);
                });
            },
        );
        texts(&out.shapes, &mut seen);
        assert!(got.is_none());
        assert!(
            !seen.iter().any(|(t, _)| t == "不该出现"),
            "面板收起了还在画内容"
        );
    }

    /// 时间戳：分秒补零，过了整点才带小时
    #[test]
    fn stamp_is_mm_ss_then_h_mm_ss() {
        assert_eq!(stamp(0.0), "00:00");
        assert_eq!(stamp(5.9), "00:05");
        assert_eq!(stamp(65.0), "01:05");
        assert_eq!(stamp(599.0), "09:59");
        assert_eq!(stamp(3600.0), "1:00:00");
        assert_eq!(stamp(3661.0), "1:01:01");
        // 负数按 0 处理，别出现 "-1:-1"
        assert_eq!(stamp(-3.0), "00:00");
    }

    /// 宽度：普通窗口里 180–320 之间，极窄窗口不许把画面全糊住
    #[test]
    fn panel_width_stays_in_range() {
        let wide = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1920.0, 1080.0));
        assert!((180.0..=320.0).contains(&width_for(wide)));
        let narrow = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 600.0));
        assert!(
            width_for(narrow) <= 300.0 * 0.6,
            "窄窗口下面板占了画面 {} 成",
            width_for(narrow) / 300.0
        );
        let tiny = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(90.0, 400.0));
        assert!(
            width_for(tiny) <= 60.0 + 0.001,
            "极小窗口没有兜住：{}",
            width_for(tiny)
        );
    }
}
