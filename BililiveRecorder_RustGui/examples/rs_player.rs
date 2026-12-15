//! 独立播放器探针（`cargo run --release --example rs_player -- <文件>`）。
//!
//! 录制是 core 的事，管理是 GUI 的事，播放器只管把文件放到屏幕上。
//! GUI 或命令行把它拉起来就行，解码、上屏、弹幕全在自己进程里：
//! D3D11 硬解 + `WGL_NV_DX_interop2` 零拷贝要求「解码器和 GL 同进程同卡」，
//! 这一条在这个 exe 里天然满足，所以拆出去不影响任何性能。
//!
//! 用法：
//! ```text
//! cargo run --release --example rs_player -- <文件> [选项]
//!   --seek <秒>        起播位置，默认 0
//!   --title <文字>     窗口标题，默认用文件名
//!   --alpha <0.15~1>   控制条/弹幕不透明度，默认 0.70
//!   --decode auto|cpu  解码方式，默认 auto（核显/独显能硬解就硬解）
//!   --gpu auto|nvidia|amd|intel  首选显卡，默认 auto（按上屏卡走）
//!   --no-low-latency   关掉低延迟解码（默认开）
//!   --no-danmaku       不显示弹幕
//!   --stats            每秒往 stdout 打一行播放统计（位置/帧率/累计帧数）
//!   --auto-exit <秒>   播完这么多秒自动退出，脚本化测试用
//! ```

#![allow(dead_code, unused_imports)] // 这些文件用 #[path] 把 src 编进来，未用到的分支不算问题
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
use std::time::{Duration, Instant};

/// 命令行参数。解析失败直接打用法退出，不做「猜」。
struct Args {
    file: PathBuf,
    seek: f64,
    title: Option<String>,
    alpha: f32,
    decode: String,
    gpu: String,
    low_latency: bool,
    danmaku: bool,
    stats: bool,
    auto_exit: Option<f64>,
    /// 窗口左上角，GUI 用上次记住的位置传进来
    pos: Option<[f32; 2]>,
    /// 窗口内容尺寸，同上
    size: Option<[f32; 2]>,
}

const USAGE: &str = "\
cargo run --release --example rs_player -- <文件> [选项]
  --seek <秒>         起播位置，默认 0
  --title <文字>      窗口标题，默认用文件名
  --alpha <0.15~1>    控制条/弹幕不透明度，默认 0.70
  --decode auto|cpu   解码方式，默认 auto
  --gpu auto|nvidia|amd|intel  首选显卡，默认 auto
  --no-low-latency    关掉低延迟解码
  --no-danmaku        不显示弹幕
  --stats             每秒打一行统计
  --auto-exit <秒>    播这么多秒后自动退出
  --pos <x,y>         窗口左上角坐标
  --size <宽,高>      窗口内容尺寸";

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let mut file: Option<PathBuf> = None;
    let mut a = Args {
        file: PathBuf::new(),
        seek: 0.0,
        title: None,
        alpha: 0.70,
        decode: "auto".into(),
        gpu: "auto".into(),
        low_latency: true,
        danmaku: true,
        stats: false,
        auto_exit: None,
        pos: None,
        size: None,
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => return Err(String::new()),
            "--seek" => {
                let v = it.next().ok_or("--seek 后面要跟秒数")?;
                a.seek = v.parse().map_err(|_| format!("--seek 不是数字：{v}"))?;
            }
            "--title" => a.title = Some(it.next().ok_or("--title 后面要跟文字")?),
            "--alpha" => {
                let v = it.next().ok_or("--alpha 后面要跟数值")?;
                a.alpha = v.parse().map_err(|_| format!("--alpha 不是数字：{v}"))?;
            }
            "--decode" => a.decode = it.next().ok_or("--decode 后面要跟 auto/cpu")?,
            "--gpu" => a.gpu = it.next().ok_or("--gpu 后面要跟显卡名")?,
            "--pos" => {
                let v = it.next().ok_or("--pos 后面要跟 x,y")?;
                let (x, y) = v.split_once(',').ok_or("--pos 要写成 x,y")?;
                a.pos = Some([
                    x.trim()
                        .parse()
                        .map_err(|_| format!("--pos 的 x 不是数字：{x}"))?,
                    y.trim()
                        .parse()
                        .map_err(|_| format!("--pos 的 y 不是数字：{y}"))?,
                ]);
            }
            "--size" => {
                let v = it.next().ok_or("--size 后面要跟 宽,高")?;
                let (w, h) = v.split_once(',').ok_or("--size 要写成 宽,高")?;
                a.size = Some([
                    w.trim()
                        .parse()
                        .map_err(|_| format!("--size 的宽不是数字：{w}"))?,
                    h.trim()
                        .parse()
                        .map_err(|_| format!("--size 的高不是数字：{h}"))?,
                ]);
            }
            "--no-low-latency" => a.low_latency = false,
            "--no-danmaku" => a.danmaku = false,
            "--stats" => a.stats = true,
            "--auto-exit" => {
                let v = it.next().ok_or("--auto-exit 后面要跟秒数")?;
                a.auto_exit = Some(
                    v.parse()
                        .map_err(|_| format!("--auto-exit 不是数字：{v}"))?,
                );
            }
            other if other.starts_with("--") => return Err(format!("不认识的选项：{other}")),
            other => {
                if file.is_some() {
                    return Err(format!("只能给一个文件，多出来的是：{other}"));
                }
                file = Some(PathBuf::from(other));
            }
        }
    }
    a.file = file.ok_or("没给文件")?;
    if !a.file.is_file() {
        return Err(format!("文件不存在：{}", a.file.display()));
    }
    a.alpha = a.alpha.clamp(0.15, 1.0);
    Ok(a)
}

struct PlayerApp {
    p: player::Player,
    alpha: f32,
    stats: bool,
    auto_exit: Option<f64>,
    t0: Instant,
    /// 上一次打统计的时刻与当时的累计帧数，用来算瞬时帧率
    last_stat: Instant,
    last_frames: u64,
    alive: bool,
}

impl PlayerApp {
    fn print_stat(&mut self) {
        let el = self.last_stat.elapsed().as_secs_f64().max(1e-3);
        let frames = self.p.frames();
        let fps = (frames.saturating_sub(self.last_frames)) as f64 / el;
        let err = self.p.error.as_deref().unwrap_or("-");
        println!(
            "[stat] t={:.1}s pos={:.2}/{:.2} state={} fps={:.1} frames={} err={}",
            self.t0.elapsed().as_secs_f64(),
            self.p.played,
            self.p.dur(),
            state_name(&self.p.state),
            fps,
            frames,
            err
        );
        self.last_stat = Instant::now();
        self.last_frames = frames;
    }
}

fn state_name(s: &player::State) -> &'static str {
    match s {
        player::State::Playing => "playing",
        player::State::Paused => "paused",
        player::State::Waiting => "waiting",
        player::State::Failed => "failed",
    }
}

impl eframe::App for PlayerApp {
    fn update(&mut self, ctx: &egui::Context, _f: &mut eframe::Frame) {
        self.p.tick(ctx);
        if self.alive {
            // `ui_viewport` 是「整窗铺满」的入口，没有 egui 的浮窗外框
            self.alive = self.p.ui_viewport(ctx, self.alpha);
        }
        if self.stats && self.last_stat.elapsed() >= Duration::from_secs(1) {
            self.print_stat();
        }
        if let Some(secs) = self.auto_exit {
            if self.t0.elapsed().as_secs_f64() >= secs {
                if self.stats {
                    self.print_stat();
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if !self.alive {
            if self.stats {
                self.print_stat();
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

fn main() -> eframe::Result<()> {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("{e}");
            }
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };

    // 硬解路径不需要 ffmpeg；这里找它只是为了软解兜底和探测时长。
    // 部署目录里有 ffmpeg.exe 就用它，没有再退回 PATH。
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_default();
    let ffmpeg = player::find_ffmpeg(&exe_dir, "").unwrap_or_else(|| PathBuf::from("ffmpeg"));

    // 解码方式与首选显卡：和 GUI 设置页里那三项是同一套开关
    player::apply_prefs(&args.decode, &args.gpu, args.low_latency);

    let dir = args
        .file
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let title = args.title.clone().unwrap_or_else(|| {
        args.file
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "RS 播放器".into())
    });

    let mut p = player::Player::start(
        ffmpeg,
        dir,
        Vec::new(),
        title.clone(),
        Some(args.file.clone()),
    );
    p.show_danmaku = args.danmaku;
    if args.seek > 0.0 {
        p.seek(args.seek);
    }

    let win_title = format!("{title} · RS 播放器");
    let mut vb = egui::ViewportBuilder::default()
        .with_title(win_title)
        .with_app_id("rs-player")
        .with_min_inner_size([200.0, 200.0]);
    vb = match (args.pos, args.size) {
        (Some([x, y]), Some([w, h])) => vb.with_position([x, y]).with_inner_size([w, h]),
        (Some([x, y]), None) => vb.with_position([x, y]).with_inner_size([960.0, 600.0]),
        (None, Some([w, h])) => vb.with_inner_size([w, h]),
        (None, None) => vb.with_inner_size([960.0, 600.0]),
    };
    let opts = eframe::NativeOptions {
        viewport: vb,
        ..Default::default()
    };
    let alpha = args.alpha;
    let stats = args.stats;
    let auto_exit = args.auto_exit;
    eframe::run_native(
        "rs-player",
        opts,
        Box::new(move |_cc| {
            Ok(Box::new(PlayerApp {
                p,
                alpha,
                stats,
                auto_exit,
                t0: Instant::now(),
                last_stat: Instant::now(),
                last_frames: 0,
                alive: true,
            }))
        }),
    )
}
