//! 手绘码率折线：Y 轴刻度、时间刻度、渐变尾迹。
use crate::App;
use crate::plot_math::*;
use crate::series::Series;
use crate::util::*;
use eframe::egui;

impl App {
    /// 手绘码率折线：占满 rect，左侧 Y 刻度、底部时间刻度，宽度不受布局游标影响
    pub(crate) fn draw_sparkline(
        &self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        s: &Series,
        recording: bool,
        x0: f64,
        x1: f64,
        y_max: f64,
        ma_short: usize,
        ma_long: usize,
    ) {
        let th = &self.th;
        let painter = ui.painter_at(rect);
        let axis_w = 26.0;
        let label_h = 14.0;
        let plot = egui::Rect::from_min_max(
            egui::pos2(rect.left() + axis_w, rect.top() + 2.0),
            egui::pos2(rect.right() - 2.0, rect.bottom() - label_h),
        );
        if plot.width() < 20.0 || plot.height() < 16.0 {
            return;
        }

        let grid = egui::Stroke::new(0.5, th.line.gamma_multiply(0.8));
        let font = egui::FontId::proportional(8.5);

        // 横向网格 + Y 刻度
        let step = y_max / 4.0;
        let dec = if step < 1.0 { 1 } else { 0 };
        for i in 0..=4 {
            let y = plot.top() + plot.height() * i as f32 / 4.0;
            painter.line_segment(
                [egui::pos2(plot.left(), y), egui::pos2(plot.right(), y)],
                grid,
            );
            let v = y_max * (1.0 - i as f64 / 4.0);
            painter.text(
                egui::pos2(plot.left() - 4.0, y),
                egui::Align2::RIGHT_CENTER,
                format!("{:.*}", dec, v),
                font.clone(),
                th.muted,
            );
        }
        // 纵向网格：中间 4 条照旧，最左、最右这两根边线不画（它会贴着裁剪边界，
        // 和面积右端叠在一起像一条描边），时间刻度仍然 6 个
        for i in 0..=5 {
            let x = plot.left() + plot.width() * i as f32 / 5.0;
            if i != 0 && i != 5 {
                painter.line_segment(
                    [egui::pos2(x, plot.top()), egui::pos2(x, plot.bottom())],
                    grid,
                );
            }
            let t = x0 + (x1 - x0) * i as f64 / 5.0;
            let align = if i == 0 {
                egui::Align2::LEFT_TOP
            } else if i == 5 {
                egui::Align2::RIGHT_TOP
            } else {
                egui::Align2::CENTER_TOP
            };
            painter.text(
                egui::pos2(x, plot.bottom() + 2.0),
                align,
                clock_label(t),
                font.clone(),
                th.muted,
            );
        }

        let map = |t: f64, v: f64| {
            let fx = ((t - x0) / (x1 - x0)).clamp(0.0, 1.0) as f32;
            let fy = (v / y_max).clamp(0.0, 1.0) as f32;
            egui::pos2(
                plot.left() + fx * plot.width(),
                plot.bottom() - fy * plot.height(),
            )
        };

        // 样本全集：均线要用窗口外的历史才能从左边一直画到头，不能只取窗口内的点
        let all: Vec<(f64, f64)> = s.samples().map(|x| (x.time, x.mbps)).collect();

        // 左边界外多留两秒：曲线从窗口左侧自然滑入，而不是到点就整段断掉
        let mut pts: Vec<(f64, f64)> = all
            .iter()
            .copied()
            .filter(|p| p.0 >= x0 - 2.0 && p.1.is_finite())
            .collect();
        // 面积单独一份：右端只水平补到边界（不按斜率抬升），否则会沿边缘拖出一条竖直窄条
        let mut fill_pts = pts.clone();
        if recording {
            if let Some(&(lt, lv)) = pts.last() {
                let gap = x1 - lt;
                if gap > 0.02 && gap < 3.0 {
                    fill_pts.push((x1, lv));
                }
            }
        }

        if recording && pts.len() >= 2 {
            // 切角平滑：每帧 X 轴都在滑动，折线必须是圆润的，否则看着一顿一顿
            let filled: Vec<egui::Pos2> = chaikin(&fill_pts, 2)
                .iter()
                .map(|&(t, v)| map(t, v))
                .collect();
            // 面积：逐段四边形填，避免非凸多边形填充出错。
            // 两端各做一段透明度渐隐，否则色块垂直收口的那条边（尤其贴着最右侧时）
            // 会形成一条明显的竖线，看着像图表被框了一道边
            let base_l = plot.bottom();
            let fade_w = 14.0f32;
            let [ar, ag, ab, aa] = th.area.to_array();
            for w in filled.windows(2) {
                let cx = (w[0].x + w[1].x) * 0.5;
                let k = (((cx - plot.left()) / fade_w).min((plot.right() - cx) / fade_w))
                    .clamp(0.0, 1.0);
                if k <= 0.0 {
                    continue;
                }
                let quad = vec![
                    egui::pos2(w[0].x, base_l),
                    w[0],
                    w[1],
                    egui::pos2(w[1].x, base_l),
                ];
                let fill = egui::Color32::from_rgba_unmultiplied(ar, ag, ab, (aa as f32 * k) as u8);
                painter.add(egui::Shape::convex_polygon(quad, fill, egui::Stroke::NONE));
            }
            // 主线只画真实采样点，末端那一小截用淡出补到边界，不留一条假的红线
            let line: Vec<egui::Pos2> = chaikin(&pts, 2).iter().map(|&(t, v)| map(t, v)).collect();
            painter.add(egui::Shape::line(line, egui::Stroke::new(1.8, th.up)));
            fading_tail(&pts, x1, th.up, 1.8, &map, &painter);

            // 均线：用全量样本算滑动均值（前面补上窗口外的历史，左边才不会空一段），
            // 再裁到窗口内；末端同样淡出到边界，两条线从左边一直贯穿到右边
            for (window, color) in [(ma_short, th.short), (ma_long, th.long)] {
                if window == 0 || all.len() < window {
                    continue;
                }
                let mut sum = 0.0;
                let mut out: Vec<(f64, f64)> = Vec::with_capacity(all.len());
                for i in 0..all.len() {
                    sum += all[i].1;
                    if i >= window {
                        sum -= all[i - window].1;
                    }
                    if i + 1 >= window {
                        out.push((all[i].0, sum / window as f64));
                    }
                }
                out.retain(|p| p.0 >= x0 - 2.0);
                if out.len() < 2 {
                    continue;
                }
                let line: Vec<egui::Pos2> =
                    chaikin(&out, 2).iter().map(|&(t, v)| map(t, v)).collect();
                painter.add(egui::Shape::line(line, egui::Stroke::new(1.1, color)));
                fading_tail(&out, x1, color, 1.1, &map, &painter);
            }
        } else {
            painter.line_segment(
                [
                    egui::pos2(plot.left(), plot.bottom() - 0.5),
                    egui::pos2(plot.right(), plot.bottom() - 0.5),
                ],
                egui::Stroke::new(1.2, th.up.gamma_multiply(0.6)),
            );
        }
    }
}
