use std::collections::VecDeque;

/// 本轮录制开始后先跳过的样本数（按 2 秒一采样算，约 4 秒）。
/// 首包会一次性把缓冲写进统计，瞬时码率虚高，峰值不该被它定义。
const WARMUP: usize = 2;

/// 取已升序排列样本的 p 分位（p 取 0.0~1.0）
fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() { return 0.0; }
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Clone, Debug)]
pub struct Sample {
    pub time: f64,
    pub mbps: f64,
    pub disk_mbps: f64,
}

#[derive(Clone)]
pub struct Series {
    data: VecDeque<Sample>,
    capacity: usize,
}

impl Series {
    pub fn new(capacity: usize) -> Self {
        Self { data: VecDeque::with_capacity(capacity), capacity }
    }

    /// 加入一个采样点。非有限值（NaN / Infinity）按 0 处理，免得折线图坐标出错。
    pub fn push(&mut self, mut s: Sample) {
        if !s.mbps.is_finite() { s.mbps = 0.0; }
        if !s.disk_mbps.is_finite() { s.disk_mbps = 0.0; }
        if !s.time.is_finite() { s.time = 0.0; }
        if self.data.len() >= self.capacity {
            self.data.pop_front();
        }
        self.data.push_back(s);
    }

    pub fn clear(&mut self) {
        self.data.clear();
    }

    pub fn len(&self) -> usize { self.data.len() }
    pub fn is_empty(&self) -> bool { self.data.is_empty() }

    /// 最后一个采样点的时刻。闲置房间用它把时间轴右端钉住，不再跟墙钟滑。
    pub fn last_time(&self) -> Option<f64> {
        self.data.back().map(|s| s.time)
    }

    pub fn points(&self) -> egui_plot::PlotPoints {
        egui_plot::PlotPoints::from(
            self.data.iter().map(|s| [s.time, s.mbps]).collect::<Vec<_>>()
        )
    }

    /// 面积填充用：折线点 + 底边闭合。不足 2 个点时返回空。
    pub fn area_points(&self) -> Vec<[f64; 2]> {
        if self.data.len() < 2 { return Vec::new(); }
        let mut pts: Vec<[f64; 2]> = self.data.iter().map(|s| [s.time, s.mbps]).collect();
        let (t0, t1) = (pts[0][0], pts[pts.len() - 1][0]);
        pts.push([t1, 0.0]);
        pts.push([t0, 0.0]);
        pts
    }

    pub fn disk_points(&self) -> egui_plot::PlotPoints {
        egui_plot::PlotPoints::from(
            self.data.iter().map(|s| [s.time, s.disk_mbps]).collect::<Vec<_>>()
        )
    }

    pub fn ma(&self, window: usize) -> egui_plot::PlotPoints {
        let mut pts = Vec::with_capacity(self.data.len());
        let v: Vec<&Sample> = self.data.iter().collect();
        for i in 0..v.len() {
            if i + 1 < window { continue; }
            let sum: f64 = v[i + 1 - window..=i].iter().map(|s| s.mbps).sum();
            pts.push([v[i].time, sum / window as f64]);
        }
        egui_plot::PlotPoints::from(pts)
    }

    pub fn last(&self) -> Option<&Sample> { self.data.back() }
    pub fn samples(&self) -> impl Iterator<Item = &Sample> { self.data.iter() }

    pub fn last_n_avg(&self, n: usize) -> f64 {
        if self.data.len() < n || n == 0 { return 0.0; }
        let start = self.data.len() - n;
        let sum: f64 = self.data.iter().skip(start).map(|s| s.mbps).sum();
        sum / n as f64
    }

    /// 均值 / 峰值 / 谷值。
    /// - 只统计「有数据」的样本：码率 0 表示这一刻还没有数据（刚开录、本轮收尾），
    ///   不是真的掉到 0，不该参与统计，否则谷值永远是 0.00；
    /// - 本轮前 `WARMUP` 个样本跳过，避开首包 burst 造成的虚高峰值；
    /// - 峰值取 P99 而不是 max，单个毛刺不定义峰值；
    /// - 有效样本为空时谷值返回 NaN，界面显示「—」。
    pub fn stats(&self) -> (f64, f64, f64) {
        let mut vals: Vec<f64> = self.data.iter()
            .skip(WARMUP)
            .map(|s| s.mbps)
            .filter(|v| *v > 0.0)
            .collect();
        if vals.is_empty() { return (0.0, 0.0, f64::NAN); }
        let avg = vals.iter().sum::<f64>() / vals.len() as f64;
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let min = vals[0];
        let max = percentile_sorted(&vals, 0.99);
        (avg, max, min)
    }
}
