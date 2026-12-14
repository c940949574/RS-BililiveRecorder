//! 码率曲线的数学处理：末端外推、淡出、平滑。

/// 末端趋势外推：按最后两点的斜率把序列延到 x1，补掉 60fps 滑动与 1s 采样之间的空隙。
/// 直接横着延会拖出一条明显的水平红线，按斜率接才像曲线自己走到边上。
#[allow(dead_code)] // 曲线现在改用平滑收尾，外推留着备用
pub fn extrapolate(seq: &mut Vec<(f64, f64)>, x1: f64) {
    let Some(&(lt, lv)) = seq.last() else {
        return;
    };
    let gap = x1 - lt;
    if !(gap > 0.02 && gap < 3.0) {
        return;
    }
    let slope = if seq.len() >= 2 {
        let (t0, v0) = seq[seq.len() - 2];
        if lt - t0 > 0.01 {
            ((lv - v0) / (lt - t0)).clamp(-3.0, 3.0)
        } else {
            0.0
        }
    } else {
        0.0
    };
    seq.push((lt + gap * 0.5, (lv + slope * gap * 0.5).max(0.0)));
    seq.push((x1, (lv + slope * gap).max(0.0)));
}

/// 末端淡出尾巴：把最后一点按斜率延到右边界，但透明度一路降到 0。
/// 这样 60fps 滑动时末端不会和右边界之间留一条空档，也不会出现一条明亮的假平线。
pub fn fading_tail(
    seq: &[(f64, f64)],
    x1: f64,
    color: egui::Color32,
    width: f32,
    map: &dyn Fn(f64, f64) -> egui::Pos2,
    painter: &egui::Painter,
) {
    let Some(&(lt, lv)) = seq.last() else {
        return;
    };
    let gap = x1 - lt;
    if !(gap > 0.02 && gap < 3.0) {
        return;
    }
    let slope = if seq.len() >= 2 {
        let (t0, v0) = seq[seq.len() - 2];
        if lt - t0 > 0.01 {
            ((lv - v0) / (lt - t0)).clamp(-3.0, 3.0)
        } else {
            0.0
        }
    } else {
        0.0
    };
    let [r, g, b, _] = color.to_array();
    const STEPS: usize = 6;
    for i in 0..STEPS {
        let f0 = i as f64 / STEPS as f64;
        let f1 = (i + 1) as f64 / STEPS as f64;
        // 从 60% 不透明度一路衰减到 0
        let alpha = ((1.0 - (f0 + f1) * 0.5) * 0.6 * 255.0) as u8;
        let p0 = map(lt + gap * f0, (lv + slope * gap * f0).max(0.0));
        let p1 = map(lt + gap * f1, (lv + slope * gap * f1).max(0.0));
        painter.line_segment(
            [p0, p1],
            egui::Stroke::new(width, egui::Color32::from_rgba_unmultiplied(r, g, b, alpha)),
        );
    }
}

/// Chaikin 切角平滑：折线变圆润，且不会像 Catmull-Rom 那样过冲出峰
pub fn chaikin(pts: &[(f64, f64)], iters: usize) -> Vec<(f64, f64)> {
    let mut cur = pts.to_vec();
    for _ in 0..iters {
        if cur.len() < 3 {
            break;
        }
        let mut next: Vec<(f64, f64)> = Vec::with_capacity(cur.len() * 2);
        next.push(cur[0]);
        for w in cur.windows(2) {
            let (p, q) = (w[0], w[1]);
            next.push((p.0 * 0.75 + q.0 * 0.25, p.1 * 0.75 + q.1 * 0.25));
            next.push((p.0 * 0.25 + q.0 * 0.75, p.1 * 0.25 + q.1 * 0.75));
        }
        next.push(cur[cur.len() - 1]);
        cur = next;
    }
    cur
}
