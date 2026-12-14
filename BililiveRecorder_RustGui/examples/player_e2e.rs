//! 真实播放器的端到端测试：直接把 `src/player.rs` 编进来跑，测的是正式逻辑。
//! 用法：cargo run --release --example player_e2e -- <素材文件> [秒数]
//!
//! 目录约定：播放器按「房间号-时间」认文件，所以这里用一个同名硬链接的临时目录。

#![allow(dead_code, unused_imports)] // 这些文件用 #[path] 把 src 整个编进来，未用到的分支不算问题
#[path = "../src/audio.rs"]
mod audio;
#[path = "../src/dm_overlay.rs"]
mod dm_overlay;
#[path = "../src/dm_panel.rs"]
mod dm_panel;
#[path = "../src/gpu_view.rs"]
mod gpu_view;
#[path = "../src/media/mod.rs"]
mod media;
#[path = "../src/player.rs"]
mod player;

use eframe::egui;
use std::path::PathBuf;
use std::time::Instant;

struct App {
    p: player::Player,
    t0: Instant,
    secs: u32,
    dur: f64,
    done: bool,
    /// 下一次模拟按右方向键（+10s 拖动）的时刻
    next_seek: f64,
    /// 待确认的拖动：注入时刻 + 注入前的位置
    pending_seek: Option<(Instant, f64)>,
    seek_ms: Vec<f64>,
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _f: &mut eframe::Frame) {
        self.p.tick(ctx);
        let el = self.t0.elapsed().as_secs_f64();
        // 每 2 秒按一次右方向键：走的是播放器真实的 seek 路径（重建解码器 + 重挂纹理）
        if el > self.next_seek && self.next_seek > 0.5 {
            let before = self.p.played;
            ctx.input_mut(|i| {
                i.events.push(egui::Event::Key {
                    key: egui::Key::ArrowRight,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::default(),
                });
            });
            self.pending_seek = Some((Instant::now(), before));
            self.next_seek += 2.0;
        }
        if let Some((t, before)) = self.pending_seek {
            // 右方向键是 +10 秒；等新位置连续出到 9 帧（约 0.15 秒）才算画面真的回来了
            if self.p.played > before + 10.15 {
                self.seek_ms.push(t.elapsed().as_secs_f64() * 1000.0);
                self.pending_seek = None;
            }
        }
        if el as u32 > self.secs {
            self.secs = el as u32;
            // 进度条秒数 vs 墙上时间：两者应该几乎同步长，差得多就是节拍没跟上
            println!(
                "墙上 {el:5.1}s | 播放进度 {:6.2}s | 状态 {:?} | 错误 {:?}",
                self.p.played,
                self.p.state,
                self.p.error.as_deref().map(|e| &e[..e.len().min(60)])
            );
        }
        if el > self.dur && !self.done {
            self.done = true;
            let mut v = self.seek_ms.clone();
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "拖动 {} 次，到重新出画：中位 {:.0}ms，最慢 {:.0}ms",
                v.len(),
                v.get(v.len() / 2).copied().unwrap_or(0.0),
                v.last().copied().unwrap_or(0.0)
            );
            println!("结束：{:.2}s", self.p.played);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if !self.p.ui_viewport(ctx, 0.5) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

fn main() -> eframe::Result<()> {
    let mut a = std::env::args().skip(1);
    let src = PathBuf::from(
        a.next()
            .unwrap_or_else(|| "D:\\temp\\rstest\\avc.flv".into()),
    );
    let dur: f64 = a.next().and_then(|s| s.parse().ok()).unwrap_or(12.0);

    // 播放器认「房间号-时间」的文件名，做一条同名硬链接放进临时目录
    let dir = PathBuf::from("D:\\temp\\rstest\\pdir");
    std::fs::create_dir_all(&dir).ok();
    let ext = src
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_else(|| "flv".into());
    let name = format!("10001-2026-12-14-000000.{ext}");
    let link = dir.join(&name);
    std::fs::remove_file(&link).ok();
    if std::fs::hard_link(&src, &link).is_err() {
        std::fs::copy(&src, &link).expect("建测试文件失败");
    }

    let opt = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 720.0]),
        vsync: true,
        ..Default::default()
    };
    eframe::run_native(
        "player_e2e",
        opt,
        Box::new(move |_cc| {
            let p = player::Player::start(
                PathBuf::from("ffmpeg"),
                dir.clone(),
                vec![name.clone()],
                "E2E".into(),
                Some(link.clone()),
            );
            Ok(Box::new(App {
                p,
                t0: Instant::now(),
                secs: 0,
                dur,
                done: false,
                next_seek: 2.0,
                pending_seek: None,
                seek_ms: Vec::new(),
            }))
        }),
    )
}
