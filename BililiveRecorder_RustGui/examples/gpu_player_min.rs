//! 最小播放器探针：把「硬解 → interop → egui PaintCallback 上屏」整条链路跑一遍。
//! 不算产物，只用来验收：画出去多少帧、有没有黑屏、帧间隔稳不稳。
//!
//! 用法：cargo run --release --example gpu_player_min -- <素材> [秒数]

#![allow(dead_code, unused_imports)] // 这些文件用 #[path] 把 src 整个编进来，未用到的分支不算问题
#[path = "../src/gpu_view.rs"]
mod gpu_view;
#[path = "../src/media/mod.rs"]
mod media;

use eframe::egui;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

struct App {
    rx: std::sync::mpsc::Receiver<media::MediaGpuFrame>,
    pb: Option<media::MediaGpuPlayback>,
    view: Arc<gpu_view::GpuPresenter>,
    got: u64,
    intervals: Vec<f64>,
    last: Option<Instant>,
    t0: Instant,
    /// 起播（含建解码器）到第一帧出画的耗时，用来量拖动进度的延迟
    t_start: Instant,
    first_ms: Option<f64>,
    dur: f64,
    done: bool,
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _f: &mut eframe::Frame) {
        while let Ok(f) = self.rx.try_recv() {
            self.got += 1;
            if self.first_ms.is_none() {
                self.first_ms = Some(self.t_start.elapsed().as_secs_f64() * 1000.0);
            }
            if let Some(l) = self.last {
                self.intervals.push(l.elapsed().as_secs_f64() * 1000.0);
            }
            self.last = Some(Instant::now());
            self.view.push(f);
        }
        ctx.request_repaint_after(Duration::from_millis(16));
        let gv = Arc::clone(&self.view);
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::from_gray(18)))
            .show(ctx, |ui| {
                let rect = ui.available_rect_before_wrap();
                ui.painter().add(egui::PaintCallback {
                    rect,
                    callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |info, painter| {
                        gv.paint(info, painter)
                    })),
                });
                // 叠在画面上的文字：验证 viewport 还原后不会被缩放/错位
                ui.painter().text(
                    rect.left_top() + egui::vec2(24.0, 24.0),
                    egui::Align2::LEFT_TOP,
                    "叠字测试 ABC 123 弹幕层",
                    egui::FontId::proportional(28.0),
                    egui::Color32::from_rgb(255, 220, 0),
                );
            });
        let el = self.t0.elapsed().as_secs_f64();
        if el > self.dur && !self.done {
            self.done = true;
            let painted = self.view.画了多少帧();
            self.intervals.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let p95 = self
                .intervals
                .get((self.intervals.len() as f64 * 0.95) as usize)
                .copied()
                .unwrap_or(0.0);
            let max = self.intervals.last().copied().unwrap_or(0.0);
            println!("--- {el:.1} 秒 ---");
            println!("解码送帧 {} 帧，实际画出 {painted} 帧", self.got);
            println!(
                "上屏 {:.1} 帧/秒，帧间隔 p95 {p95:.2}ms、最大 {max:.2}ms",
                painted as f64 / el
            );
            println!("上屏失败标记：{}", self.view.失败了吗());
            println!("上屏显卡：{}", gpu_view::renderer_name());
            println!("起播到第一帧 {:.1} ms", self.first_ms.unwrap_or(-1.0));
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

fn main() -> eframe::Result<()> {
    let mut a = std::env::args().skip(1);
    let file = PathBuf::from(
        a.next()
            .unwrap_or_else(|| "D:\\temp\\rstest\\avc.flv".into()),
    );
    let dur: f64 = a.next().and_then(|s| s.parse().ok()).unwrap_or(8.0);
    let off: f64 = a.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);

    media::raise_timer_resolution();
    let opt = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 720.0]),
        vsync: true,
        ..Default::default()
    };
    // 设备必须在 winit 建好窗口之后建：主线程要留在 STA，不能先占成 MTA
    eframe::run_native(
        "gpu_player_min",
        opt,
        Box::new(move |_cc| {
            let Some(dev) = gpu_view::auto_device() else {
                println!("建不起 D3D11 设备");
                std::process::exit(2);
            };
            let (tx, rx) = sync_channel::<media::MediaGpuFrame>(2);
            let t_start = Instant::now();
            let pb = match media::MediaGpuPlayback::start(file.clone(), off, dev.clone(), tx) {
                Ok(p) => p,
                Err(e) => {
                    println!("起不来：{e}");
                    std::process::exit(3);
                }
            };
            println!(
                "{} → {}x{} @ {:.1}fps，长 {:.1}s",
                file.display(),
                pb.width,
                pb.height,
                pb.fps,
                pb.duration
            );
            Ok(Box::new(App {
                rx,
                pb: Some(pb),
                view: Arc::new(gpu_view::GpuPresenter::new(dev)),
                got: 0,
                intervals: Vec::new(),
                last: None,
                t0: Instant::now(),
                t_start,
                first_ms: None,
                dur,
                done: false,
            }))
        }),
    )
}
