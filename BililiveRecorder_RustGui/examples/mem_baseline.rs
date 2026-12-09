//! 内存基线探针：只开一个空 egui 窗口，用于测量 eframe + OpenGL 的常驻开销。
//! 不加载中文字体、不建房间列表、不碰网络。

struct Probe;

impl eframe::App for Probe {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label("baseline");
        });
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1180.0, 760.0]),
        ..Default::default()
    };
    eframe::run_native(
        "mem-baseline",
        opts,
        Box::new(|_cc| Ok(Box::new(Probe))),
    )
}
