//! 内嵌播放：ffmpeg 把画面解码成 rawvideo 走管道，这里读帧交给 egui 纹理显示。
//! 播放列表按文件时间顺序推进，录播姬切片（默认 39 分钟）后自动接下一个文件，
//! 窗口不重建，所以切片处看起来是连续的。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use eframe::egui;

/// 画质档：决定解码输出多少像素。源是竖屏时按高度算，宽度按比例，不再塞进 16:9 画布。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Quality {
    /// 高 360，省 CPU
    P360,
    /// 高 720，窗口放大后仍然清楚
    P720,
    /// 原始分辨率
    Source,
}

impl Quality {
    pub fn label(self) -> &'static str {
        match self {
            Quality::P360 => "流畅 360p",
            Quality::P720 => "清晰 720p",
            Quality::Source => "原始分辨率",
        }
    }
    fn target_height(self) -> Option<usize> {
        match self {
            Quality::P360 => Some(360),
            Quality::P720 => Some(720),
            Quality::Source => None,
        }
    }
}

/// 探测不出源帧率时的兜底：按 60 取，宁可重复帧也不能让 60fps 直播掉帧。
/// 真正的瓶颈是 rawvideo rgba 的管道带宽，1080p60 约 500MB/s，量力而行。
const DEFAULT_FPS: f64 = 60.0;
/// 输出帧率的合理区间，挡住 1000/1 这种怪值
const MIN_FPS: f64 = 1.0;
const MAX_FPS: f64 = 120.0;
const SCAN_EVERY: Duration = Duration::from_secs(2);
/// 边录边播允许落后的秒数：低于它继续播，超了就跳过去追。
/// 原来按 4MB 字节判定，在 1.4Mbps 的流上等于 24 秒，在 4K 流上又只有几秒；
/// 换成秒以后跟码率无关。
const LIVE_LAG_SECS: f64 = 2.0;
/// 落后判定单独按 500ms 走：扫盘 2 秒一次太慢，拿它当节流会白送一整拍延迟
const LAG_CHECK_EVERY: Duration = Duration::from_millis(500);
/// 没 probe 出码率时的兜底（按 1.6Mbps 估），只影响文件刚建、还读不到时长的那几秒
const FALLBACK_BPS: f64 = 200_000.0;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 找同目录的 ffprobe
fn ffprobe_path(ffmpeg: &Path) -> Option<PathBuf> {
    if let Some(dir) = ffmpeg.parent() {
        for name in ["ffprobe.exe", "ffprobe"] {
            let c = dir.join(name);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    // ffmpeg 从 PATH 找到时同目录里没有 ffprobe，再试一次 PATH
    let ok = Command::new("ffprobe")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if ok.map(|s| s.success()).unwrap_or(false) {
        return Some(PathBuf::from("ffprobe"));
    }
    None
}

/// 用 ffprobe 取源分辨率，取不到就当作未知（退回 640×360 补边）
pub fn probe_size(ffmpeg: &Path, file: &Path) -> Option<(usize, usize)> {
    let probe = ffprobe_path(ffmpeg)?;
    let mut cmd = Command::new(probe);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height",
        "-of",
        "csv=s=x:p=0",
    ])
    .arg(file)
    .stdin(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut it = text.trim().split('x');
    let w = it.next()?.trim().parse().ok()?;
    let h = it.next()?.trim().parse().ok()?;
    if w > 0 && h > 0 { Some((w, h)) } else { None }
}

/// 用 ffprobe 取文件的已录制时长（秒）。正在写入的 flv 也能拿到近似值。
pub fn probe_duration(ffmpeg: &Path, file: &Path) -> Option<f64> {
    let probe = ffprobe_path(ffmpeg)?;
    let mut cmd = Command::new(probe);
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "csv=p=0",
    ])
    .arg(file)
    .stdin(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim()
        .trim_end_matches(',')
        .parse::<f64>()
        .ok()
        .filter(|d| d.is_finite() && *d > 0.0)
}

/// 探一个文件/流里视频轨的真实帧率。
/// 优先 avg_frame_rate（直播流更准），拿不到再退回 r_frame_rate；
/// 两个都读不到就返回 None，由调用方兜底 —— 绝不能因为探测失败把 60fps 源限成 30。
fn probe_stream_fps(ffmpeg: &Path, file: &Path) -> Option<f64> {
    let probe = ffprobe_path(ffmpeg)?;
    let mut cmd = Command::new(probe);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=avg_frame_rate,r_frame_rate",
        "-of",
        "default=nw=1",
    ])
    .arg(file)
    .stdin(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut avg = None;
    let mut r = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("avg_frame_rate=") {
            avg = parse_ratio(v);
        } else if let Some(v) = line.strip_prefix("r_frame_rate=") {
            r = parse_ratio(v);
        }
    }
    avg.or(r)
}

fn parse_ratio(s: &str) -> Option<f64> {
    let s = s.trim();
    let (num, den) = match s.split_once('/') {
        Some((n, d)) => (n.parse::<f64>().ok()?, d.parse::<f64>().ok()?),
        None => (s.parse::<f64>().ok()?, 1.0),
    };
    if den <= 0.0 || num <= 0.0 {
        return None;
    }
    let v = num / den;
    if (MIN_FPS..=MAX_FPS).contains(&v) {
        Some(v)
    } else {
        None
    }
}

/// 文件是否还在被写入（30 秒内有改动）
fn is_writing(file: &Path) -> bool {
    std::fs::metadata(file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs() < 30)
        .unwrap_or(false)
}

/// 是不是 HLS 引擎写出的 fMP4：core 那边固定用 `.mp4`（recorder.rs 里按协议定扩展名）。
/// fMP4 没有全局索引，`-sseof` 这类"从文件尾往前找"的参数对它不成立，要单独走分支。
fn is_mp4_file(file: &Path) -> bool {
    file.extension()
        .map(|e| e.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false)
}

/// 落后秒数 = 比「上次追上进度那一刻」多出来的字节 ÷ 码率。
/// 拆成自由函数是为了能单测，不依赖 Player 的一堆字段。
fn lag_seconds(len: u64, eof_size: u64, bytes_per_sec: f64) -> f64 {
    let bps = if bytes_per_sec > 1_000.0 {
        bytes_per_sec
    } else {
        FALLBACK_BPS
    };
    len.saturating_sub(eof_size) as f64 / bps
}

/// 起播位置：文件还在录就跳到末尾前 2 秒跟播，别让用户从这场直播的第 0 秒看起。
/// 返回 (跳到的秒数, 是否交给 -sseof)。拿不到时长时第二项为 true。
#[allow(dead_code)] // 老 ffmpeg 路径用，硬解路径不需要
fn live_start(ffmpeg: &Path, file: &Path) -> (Option<f64>, bool) {
    live_start_if(ffmpeg, file, is_writing(file))
}

fn live_start_if(ffmpeg: &Path, file: &Path, writing: bool) -> (Option<f64>, bool) {
    if !writing {
        return (None, false);
    }
    match probe_duration(ffmpeg, file) {
        Some(d) if d > 4.0 => (Some((d - 2.0).max(0.0)), false),
        _ => (None, true),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Playing,
    Paused,
    /// 当前切片播完，等下一个切片落盘
    Waiting,
    Failed,
}

/// 解码后端。核显本或把独显关掉时没有 cuda，但 d3d11va 通常还在。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HwBackend {
    /// 纯软解
    None,
    /// N 卡：NVDEC 解码 + `scale_cuda` 在显存里缩放
    Cuda,
    /// 核显/独显的 DX11 硬解：只省解码，缩放仍走 CPU（像素与软解逐字节一致）
    D3d11,
}

/// 显式指定后端，绕过自动探测。
///
/// 用途有两个：一是让真实解码测试能跑在硬解上（平时测试不该碰驱动），
/// 二是用户想钉死某块卡时（比如带出去只走核显）可以直接指定。
/// `RS_HW_BACKEND=cuda` / `d3d11` / `none`；写 `auto` 表示照常自动探测
/// （只是允许测试环境去碰驱动），认不出来的值当作没设置。
fn forced_backend() -> Option<HwBackend> {
    let v = std::env::var("RS_HW_BACKEND").ok()?;
    match v.trim().to_ascii_lowercase().as_str() {
        "cuda" => Some(HwBackend::Cuda),
        "d3d11" | "dx11" => Some(HwBackend::D3d11),
        "none" | "off" | "soft" => Some(HwBackend::None),
        _ => None,
    }
}

/// 测试环境要不要真去碰显卡：只在有人显式设了 RS_HW_BACKEND 时才允许
fn probe_allowed() -> bool {
    !cfg!(test) || std::env::var_os("RS_HW_BACKEND").is_some()
}

/// 驱动在不在：独显被关掉时 nvidia-smi 会返回失败。
///
/// 只看 `ffmpeg -hwaccels` 里有没有 cuda 不够：那个列表是编译期写死的，
/// A 卡机也会列出来，真跑起来才报 `Cannot load nvcuda.dll`。
/// 这一层只是省掉一次没必要的 ffmpeg 启动，能不能解由 `backend_can_decode` 兜底。
fn cuda_driver_present() -> bool {
    if !probe_allowed() {
        return false;
    }
    let smi = Command::new("nvidia-smi")
        .arg("-L")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(smi, Ok(s) if s.success())
}

/// 真正拿这个文件试解一帧。
///
/// 设备能建起来不等于能解：独显被厂商软件断电、码流是这张卡不支持的编码
/// （比如老卡遇到 AV1），都会在这一步才暴露。解不出来就换下一个后端。
fn backend_can_decode(
    ffmpeg: &Path,
    file: &Path,
    backend: HwBackend,
    src: Option<(usize, usize)>,
    target_h: Option<usize>,
    fps: f64,
) -> bool {
    if backend == HwBackend::None || !probe_allowed() {
        return false;
    }
    let (pre, vf, _, _) = build_chain(src, target_h, fps, backend);
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    cmd.args(&pre);
    cmd.arg("-i").arg(file);
    cmd.args([
        "-an",
        "-sn",
        "-frames:v",
        "1",
        "-vf",
        &vf,
        "-f",
        "null",
        "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    matches!(cmd.status(), Ok(s) if s.success())
}

/// 选后端：N 卡优先，没有就退核显 DX11，都不行才软解。
///
/// 判定只用「拿真文件试解一帧」这一条：设备建得起来 ≠ 解得动。
fn pick_backend(
    ffmpeg: &Path,
    file: &Path,
    src: Option<(usize, usize)>,
    target_h: Option<usize>,
    fps: f64,
) -> HwBackend {
    // 显式指定就照办，不做二次判断：用户点名要核显/软解时别再自作主张
    if let Some(b) = forced_backend() {
        return b;
    }
    for backend in [HwBackend::Cuda, HwBackend::D3d11] {
        // N 卡先过一道驱动检查，省掉一次没必要的 ffmpeg 启动
        if backend == HwBackend::Cuda && !cuda_driver_present() {
            continue;
        }
        if backend_can_decode(ffmpeg, file, backend, src, target_h, fps) {
            return backend;
        }
    }
    HwBackend::None
}

/// 把「源尺寸 / 画质档 / 帧率 / 后端」翻成 ffmpeg 参数，
/// 返回 (解码前参数, 滤镜串, 输出宽, 输出高)。
///
/// 规则来自 1080p60 实测（核·秒/秒视频，越低越省）：
/// - 缩到 720p：软解 0.72，CUDA+`scale_cuda` 0.30，DX11+CPU 缩放 0.44；
/// - 源尺寸：软解 0.58，DX11 0.62（更差），同尺寸 `scale_cuda` 也不赚。
/// AV1 4K60 → 1080p 差距最大：软解 1.42，CUDA 0.50，DX11+CPU 缩放 1.02。
///
/// 所以只在「要缩小」时上硬解；源尺寸保持软解，因为全尺寸帧回读到内存太贵。
fn build_chain(
    src: Option<(usize, usize)>,
    target_h: Option<usize>,
    fps: f64,
    backend: HwBackend,
) -> (Vec<&'static str>, String, usize, usize) {
    let fps_txt = format!("fps={fps}");
    match (target_h, src) {
        (Some(h), Some((w, sh))) if w > 0 && sh > 0 => {
            // 宽度取偶数：YUV420 的色度平面按 2 采样，奇数宽会被 ffmpeg 报错
            let w2 = ((w * h / sh) / 2) * 2;
            match backend {
                HwBackend::Cuda => (
                    vec!["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"],
                    format!("scale_cuda={w2}:{h},{fps_txt},hwdownload,format=nv12,format=rgba"),
                    w2,
                    h,
                ),
                // DX11 没有可用的 GPU 缩放（scale_d3d11 在这版 ffmpeg 建不了帧，
                // scale_d3d12 的画质只有 25 dB），所以只借它解码，缩放留给 CPU
                HwBackend::D3d11 => (
                    vec!["-hwaccel", "d3d11va"],
                    format!("scale={w2}:{h},{fps_txt}"),
                    w2,
                    h,
                ),
                HwBackend::None => (Vec::new(), format!("scale={w2}:{h},{fps_txt}"), w2, h),
            }
        }
        (None, Some((w, sh))) if w > 0 && sh > 0 => {
            (Vec::new(), format!("scale={w}:{sh},{fps_txt}"), w, sh)
        }
        // 拿不到源分辨率：退回固定 16:9 补边，至少能播
        _ => (
            Vec::new(),
            format!(
                "scale=640:360:force_original_aspect_ratio=decrease,pad=640:360:(ow-iw)/2:(oh-ih)/2,{fps_txt}"
            ),
            640,
            360,
        ),
    }
}

/// 找 ffmpeg：设置里填的 ffmpeg.exe / ffplay.exe / 目录 → 程序目录 → PATH
pub fn find_ffmpeg(exe_dir: &Path, player_path: &str) -> Option<PathBuf> {
    // 排障开关：把 ffmpeg 当成不存在，等价于「别人机器上没装 ffmpeg」。
    // 本机 PATH 里有 ffmpeg 时，这个开关是唯一能复现那种环境的办法。
    if std::env::var("RS_NO_FFMPEG")
        .map(|v| v != "0" && !v.is_empty())
        .unwrap_or(false)
    {
        return None;
    }
    let p = player_path.trim_matches('"').trim();
    if !p.is_empty() {
        let path = Path::new(p);
        let mut dirs: Vec<&Path> = Vec::new();
        if path.is_dir() {
            dirs.push(path);
        }
        if let Some(dir) = path.parent() {
            dirs.push(dir);
        }
        for dir in dirs {
            for name in ["ffmpeg.exe", "ffmpeg"] {
                let c = dir.join(name);
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    for name in ["ffmpeg.exe", "ffmpeg"] {
        let c = exe_dir.join(name);
        if c.is_file() {
            return Some(c);
        }
    }
    let probe = Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if probe.map(|s| s.success()).unwrap_or(false) {
        return Some(PathBuf::from("ffmpeg"));
    }
    None
}

/// 硬解播放任务。解码在后台线程，纹理递给上屏器。
#[cfg(windows)]
struct GpuPlay {
    pb: crate::media::MediaGpuPlayback,
    rx: Receiver<crate::media::MediaGpuFrame>,
}

/// 上屏链路一旦确定不可用（没有 interop 扩展、注册不上），就整场不再试，
/// 免得每次拖进度条都要白摔一跤
#[cfg(windows)]
static GPU_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
fn gpu_off() -> bool {
    GPU_OFF.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(windows)]
fn set_gpu_off() {
    GPU_OFF.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 用户点名「不要碰显卡」：纯软解。设置页的「解码方式」落到这里。
static CPU_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 起播时是否允许试硬解。
/// 三层开关依次是：设置页选纯软解 → 环境变量 `RS_PLAYER=cpu/ffmpeg` → 本场已判定不可用。
#[cfg(windows)]
fn want_gpu() -> bool {
    !CPU_ONLY.load(std::sync::atomic::Ordering::Relaxed)
        && !gpu_off()
        && std::env::var("RS_PLAYER")
            .map(|v| v != "cpu")
            .unwrap_or(true)
}

/// 把设置页里的播放器选项同步到运行时开关。改完要下次起播才生效。
pub(crate) fn apply_prefs(decode: &str, gpu: &str, low_latency: bool) {
    CPU_ONLY.store(decode == "cpu", std::sync::atomic::Ordering::Relaxed);
    #[cfg(windows)]
    let vendor = match gpu {
        "nvidia" => 0x10DE,
        "amd" => 0x1002,
        "intel" => 0x8086,
        _ => 0,
    };
    #[cfg(windows)]
    crate::gpu_view::set_preferred_vendor(vendor);
    #[cfg(windows)]
    crate::media::set_low_latency(low_latency);
    let _ = (gpu, low_latency);
}

pub struct Player {
    pub title: String,
    pub state: State,
    pub error: Option<String>,
    /// 当前文件已播秒数
    pub played: f64,
    files: Vec<PathBuf>,
    idx: usize,
    proc: Option<Child>,
    /// 纯 Rust 解码播放任务；走这条时 `proc` 为 None
    rust: Option<crate::media::MediaPlayback>,
    /// 硬解 + 零拷贝上屏任务；走这条时 `rust` 和 `proc` 都是 None
    #[cfg(windows)]
    gpu: Option<GpuPlay>,
    /// 上屏器全程只建一份：interop 的打开/关闭都必须在 GL 线程，反复建容易出事
    #[cfg(windows)]
    gview: Option<Arc<crate::gpu_view::GpuPresenter>>,
    rx: Receiver<Vec<u8>>,
    tx: SyncSender<Vec<u8>>,
    tex: Option<egui::TextureHandle>,
    dir: PathBuf,
    ids: Vec<String>,
    ffmpeg: PathBuf,
    last_scan: Instant,
    frames: u64,
    /// 最近收到但还没上纹理的一帧
    pending: Option<Vec<u8>>,
    /// 追上写入进度时的文件大小，用来判断又攒了多少新数据
    eof_at_size: u64,
    /// 每秒多少字节：spawn 时用「文件大小 / 探测到的时长」估出来，
    /// 把「文件又涨了多少字节」换算成「落后多少秒」。0 表示还没估到。
    bytes_per_sec: f64,
    /// 落后判定上次跑的时间（500ms 一次，比 2 秒扫盘勤）
    last_lag_check: Instant,
    /// 声音通路；没有可用输出设备时为 None，播放继续但无声
    audio: Option<crate::audio::Audio>,
    /// 音量 0..=1，跟着 audio 同步
    pub volume: f32,
    /// 画质档
    pub quality: Quality,
    /// 解码后端：第一次起播时探一次（N 卡 → 核显 DX11 → 软解），之后沿用
    hw_decode: Option<HwBackend>,
    /// 起播时是否跳到正在录制文件的实时位置（只生效一次）
    follow_live: bool,
    /// 当前文件已录制总长（秒），进度条用；拿不到就是 0
    dur: f64,
    /// 上一次推算总时长时对应的文件大小；正在录制切片会不断变长，靠它判断还在不在写
    dur_ref_size: u64,
    /// 上一次给 dur 累加真实时间的时刻
    dur_tick: Instant,
    /// 这一片是否还在被写入（每 2 秒 stat 一次更新）
    dur_live: bool,
    /// 这一片的时长是否已经用 ffprobe 校准过（写完才校准一次）
    dur_calibrated: bool,
    /// 当前这一片的真实帧率：ffmpeg 按它输出，played 也按它推进
    fps: f64,
    /// 画面是否按源比例显示；关掉就跟着窗口比例铺满（会拉伸）
    pub keep_aspect: bool,
    /// 下一次起播直接交给 -sseof（拿不到时长时用）
    tail_once: bool,
    /// 当前这一段解码输出的像素尺寸（随源比例变，不再固定 16:9）
    frame_w: usize,
    frame_h: usize,
    /// 弹幕层：读同名的 .xml，按 played 对齐显示
    dm: crate::dm_overlay::DmTrack,
    /// 弹幕显示开关
    pub show_danmaku: bool,
    /// 弹幕不透明度（0.1~1.0）。文字和描边一起乘，调低就当半透明水印看
    pub dm_alpha: f32,
    /// 右侧弹幕评论栏（带时间戳的列表）是否展开；底栏那个按钮点一下开、再点一下收
    pub show_dm_list: bool,
    /// 这台机器上根本没找到 ffmpeg.exe（界面起播时会置位）。
    /// 只影响兜底链路的提示文案，不影响纯 Rust 起播。
    pub no_ffmpeg: bool,
}

#[allow(dead_code)] // start/ui 是给 e2e 示例直接驱动的入口
impl Player {
    pub fn start(
        ffmpeg: PathBuf,
        dir: PathBuf,
        ids: Vec<String>,
        title: String,
        start: Option<PathBuf>,
    ) -> Self {
        Self::start_with(ffmpeg, dir, ids, title, start, Quality::Source)
    }

    pub fn start_with(
        ffmpeg: PathBuf,
        dir: PathBuf,
        ids: Vec<String>,
        title: String,
        start: Option<PathBuf>,
        quality: Quality,
    ) -> Self {
        let (tx, rx) = sync_channel(4);
        // 单元测试里不占音频设备，免得出声或和别的进程抢独占
        let audio = if cfg!(test) {
            None
        } else {
            crate::audio::Audio::new(ffmpeg.clone())
        };
        let mut p = Self {
            title,
            state: State::Waiting,
            error: None,
            played: 0.0,
            files: Vec::new(),
            idx: 0,
            proc: None,
            rust: None,
            #[cfg(windows)]
            gpu: None,
            #[cfg(windows)]
            gview: None,
            rx,
            tx,
            tex: None,
            dir,
            ids,
            ffmpeg,
            last_scan: Instant::now(),
            frames: 0,
            pending: None,
            eof_at_size: 0,
            bytes_per_sec: 0.0,
            last_lag_check: Instant::now(),
            audio,
            volume: 1.0,
            quality,
            hw_decode: None,
            follow_live: !cfg!(test),
            dur: 0.0,
            dur_ref_size: 0,
            dur_tick: Instant::now(),
            dur_live: false,
            dur_calibrated: false,
            fps: DEFAULT_FPS,
            keep_aspect: true,
            tail_once: false,
            frame_w: 640,
            frame_h: 360,
            dm: crate::dm_overlay::DmTrack::new(),
            show_danmaku: true,
            dm_alpha: 0.50,
            show_dm_list: false,
            no_ffmpeg: false,
        };
        p.files = p.scan();
        if let Some(s) = start {
            p.idx = p
                .files
                .iter()
                .position(|f| f == &s)
                .unwrap_or_else(|| p.files.len().saturating_sub(1));
        } else {
            p.idx = p.files.len().saturating_sub(1);
        }
        p.spawn(0.0);
        p
    }

    /// 当前这一片的时长（秒）；拿不到就是 0
    pub fn dur(&self) -> f64 {
        self.dur
    }

    /// 累计解出并画出去的帧数，独立播放器的统计行用它算帧率
    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn stop(&mut self) {
        self.kill_proc();
    }

    fn kill_proc(&mut self) {
        #[cfg(windows)]
        {
            if let Some(g) = self.gview.as_ref() {
                // 先把 GL 那边的注册拆掉再让解码器死，否则纹理会带着注册一起释放
                g.reset();
            }
            self.stop_decode_threads();
        }
        self.stop_sources();
    }

    /// 暂停专用：只把解码停掉，最后一帧连同上屏注册都留着，
    /// 否则一点暂停画面就变成「等待画面…」。
    fn pause_keep_frame(&mut self) {
        #[cfg(windows)]
        self.stop_decode_threads();
        self.stop_sources();
    }

    #[cfg(windows)]
    fn stop_decode_threads(&mut self) {
        if let Some(mut g) = self.gpu.take() {
            // 先丢掉接收端：解码线程可能正卡在「队列满的 send」上，
            // 直接 join 会等成死锁
            drop(g.rx);
            g.pb.stop();
        }
    }

    fn stop_sources(&mut self) {
        if let Some(mut r) = self.rust.take() {
            r.stop();
        }
        // 线程已经停了，队列里剩的旧帧直接扔掉，别让下一场起播先吞到上一条流的画面
        while self.rx.try_recv().is_ok() {}
        if let Some(mut c) = self.proc.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(a) = &mut self.audio {
            a.stop();
        }
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        if let Some(a) = &self.audio {
            a.set_volume(self.volume);
        }
    }

    /// 录播姬能落两种文件：AVC/HEVC 走 FLV，AV1 走 HLS，产物是 fMP4（扩展名 mp4）
    fn is_rec(p: &Path) -> bool {
        p.extension()
            .map(|x| x.eq_ignore_ascii_case("flv") || x.eq_ignore_ascii_case("mp4"))
            .unwrap_or(false)
    }

    /// 该房间的所有录播文件，按修改时间升序
    fn scan(&self) -> Vec<PathBuf> {
        let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        for e in rd.flatten() {
            let path = e.path();
            let Ok(meta) = e.metadata() else { continue };
            let name = e.file_name().to_string_lossy().to_string();
            if meta.is_dir() {
                if Self::matches(&name, &self.ids) {
                    Self::walk(&path, 0, &mut found);
                }
            } else if Self::is_rec(&path)
                && Self::matches(&name, &self.ids)
                && let Ok(t) = meta.modified()
            {
                found.push((t, path));
            }
        }
        found.sort_by_key(|a| a.0);
        found.into_iter().map(|(_, p)| p).collect()
    }

    fn matches(name: &str, ids: &[String]) -> bool {
        // ids 为空 = 不过滤：独立播放器（rs-player.exe）只给文件路径、不给房间号，
        // 这时候同目录里的录制文件都算它的播放列表，点「下一片」才有东西可切
        if ids.is_empty() {
            return true;
        }
        let name = name.trim();
        if ids.iter().any(|i| name == i) {
            return true;
        }
        name.split(|c: char| c == '-' || c == '_' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .any(|seg| ids.iter().any(|i| seg == i))
    }

    fn walk(dir: &Path, depth: usize, out: &mut Vec<(std::time::SystemTime, PathBuf)>) {
        if depth > 3 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                Self::walk(&p, depth + 1, out);
            } else if Self::is_rec(&p)
                && let Ok(t) = m.modified()
            {
                out.push((t, p));
            }
        }
    }

    /// 当前文件是否还在被写入（30 秒内有改动）
    fn current_is_writing(&self) -> bool {
        self.files
            .get(self.idx)
            .and_then(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok())
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs() < 30)
            .unwrap_or(false)
    }

    fn refresh_files(&mut self) {
        let cur = self.files.get(self.idx).cloned();
        let fresh = self.scan();
        self.files = fresh;
        if let Some(c) = cur.clone() {
            self.idx = self
                .files
                .iter()
                .position(|f| f == &c)
                .unwrap_or_else(|| self.files.len().saturating_sub(1));
        }
    }

    /// 起一个 ffmpeg 解码当前文件。offset 是文件内起播位置（秒）。
    fn spawn(&mut self, offset: f64) {
        self.kill_proc();
        let Some(file) = self.files.get(self.idx).cloned() else {
            self.state = State::Waiting;
            return;
        };
        self.frames = 0;
        // 纯 Rust 解码（默认走这条）。RS_PLAYER=ffmpeg 退回老链路，方便对照排障。
        if std::env::var("RS_PLAYER")
            .map(|v| v != "ffmpeg")
            .unwrap_or(true)
        {
            let mut off = offset;
            if self.follow_live {
                self.follow_live = false;
                // 正在录的片：直接落到最末尾那个关键帧，别从这场直播的 0 秒开始看
                if is_writing(&file) {
                    off = f64::INFINITY;
                }
            }
            // 先试硬解 + 零拷贝上屏。解码在显卡上、画面不进内存，1080p60 才有余量
            #[cfg(windows)]
            if !cfg!(test)
                && want_gpu()
                && let Some(dev) = crate::gpu_view::auto_device()
            {
                let (gtx, grx) = sync_channel::<crate::media::MediaGpuFrame>(2);
                match crate::media::MediaGpuPlayback::start(file.clone(), off, dev.clone(), gtx) {
                    Ok(pb) => {
                        if self.gview.is_none() {
                            self.gview = Some(Arc::new(crate::gpu_view::GpuPresenter::new(dev)));
                        }
                        self.frame_w = pb.width;
                        self.frame_h = pb.height;
                        self.fps = pb.fps;
                        self.dur = pb.duration;
                        self.dur_ref_size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                        self.bytes_per_sec = if pb.duration > 0.5 {
                            self.dur_ref_size as f64 / pb.duration
                        } else {
                            0.0
                        };
                        self.played = if off.is_finite() {
                            pb.start.min(pb.duration)
                        } else {
                            pb.duration
                        };
                        let audio_at = pb.start;
                        self.gpu = Some(GpuPlay { pb, rx: grx });
                        self.tex = None;
                        self.state = State::Playing;
                        self.error = None;
                        if let Some(a) = &mut self.audio {
                            a.set_volume(self.volume);
                            a.play(&file, audio_at);
                        }
                        return;
                    }
                    Err(e) => {
                        self.error = Some(format!("硬解没起来，退回纯 Rust：{e}"));
                    }
                }
            }
            match crate::media::MediaPlayback::start(
                file.clone(),
                off,
                self.quality.target_height(),
                self.tx.clone(),
            ) {
                Ok(pb) => {
                    self.frame_w = pb.width;
                    self.frame_h = pb.height;
                    self.fps = pb.fps;
                    self.dur = pb.duration;
                    self.dur_ref_size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                    self.bytes_per_sec = if pb.duration > 0.5 {
                        self.dur_ref_size as f64 / pb.duration
                    } else {
                        0.0
                    };
                    // 进度条回填用真实出画时间：拖到 25 秒就是从 25 秒开始出画，
                    // 不是从它前面那个关键帧（AV1 的 GOP 有 4 秒，差得看得见）
                    self.played = if off.is_finite() {
                        pb.start.min(pb.duration)
                    } else {
                        pb.duration
                    };
                    // 视频总是从关键帧起播，音频必须对齐到同一时刻，否则音画差一个 GOP
                    let audio_at = pb.start;
                    self.rust = Some(pb);
                    self.state = State::Playing;
                    self.error = None;
                    // 声音也走纯 Rust（symphonia 解 AAC）
                    if let Some(a) = &mut self.audio {
                        a.set_volume(self.volume);
                        a.play(&file, audio_at);
                    }
                    return;
                }
                Err(e) => {
                    // 解不了就退回 ffmpeg，别让画面黑着
                    self.error = Some(if self.no_ffmpeg {
                        format!("纯 Rust 解码没起来：{e}（这台机器上也没有 ffmpeg.exe 可以兜底）")
                    } else {
                        format!("纯 Rust 解码没起来，已退回 ffmpeg：{e}")
                    });
                }
            }
        }
        // 起播时如果目标文件还在录，直接跳到实时位置，别让用户从这场直播的第 0 秒开始看
        let mut offset = offset;
        let mut seek_tail = self.tail_once;
        self.tail_once = false;
        let total = probe_duration(&self.ffmpeg, &file).unwrap_or(0.0);
        self.dur = total;
        // 帧率跟着源走：50fps 的直播就按 50 输出，30fps 的别硬灌成 60（白烧 CPU 还制造重复帧）
        self.fps = probe_stream_fps(&self.ffmpeg, &file).unwrap_or(DEFAULT_FPS);
        // 记下"这个时长对应多大的文件"，后面文件变长时用它判断还在不在写
        self.dur_ref_size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        // 顺手估一下码率（字节/秒）。文件刚建时 duration 还是 0，这时保留上一次的值
        if total > 0.5 && self.dur_ref_size > 4096 {
            self.bytes_per_sec = self.dur_ref_size as f64 / total;
        }
        self.dur_tick = Instant::now();
        self.dur_calibrated = false;
        if self.follow_live {
            self.follow_live = false;
            match live_start_if(&self.ffmpeg, &file, is_writing(&file)) {
                (Some(o), _) => offset = o,
                (None, true) => seek_tail = true,
                _ => {}
            }
        }
        self.played = offset;
        // 输出尺寸跟着源走：竖屏就是竖的，不再塞进 16:9 画布，
        // 否则 1080 宽被压到 202 再放大，画面自然糊。
        let (sw, sh) = probe_size(&self.ffmpeg, &file).unwrap_or((0, 0));
        // 硬解只在「要缩小」时才划算，判断交给 build_chain；这里先把后端探出来：
        // N 卡优先，没有就退核显 DX11，都不行才软解。探一次就缓存，起播不再等
        let src = if sw > 0 && sh > 0 {
            Some((sw, sh))
        } else {
            None
        };
        let target_h = self.quality.target_height();
        let hw = match self.hw_decode {
            Some(b) => b,
            None => {
                let b = pick_backend(&self.ffmpeg, &file, src, target_h, self.fps);
                self.hw_decode = Some(b);
                b
            }
        };
        let (hw_args, vf, fw, fh) = build_chain(src, target_h, self.fps, hw);
        self.frame_w = fw;
        self.frame_h = fh;
        let frame_bytes = fw * fh * 4;
        let mut cmd = Command::new(&self.ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-re"]);
        // -hwaccel 必须放在 -i 之前才生效
        cmd.args(&hw_args);
        // fMP4 的时长能靠 moof 里的 tfdt 算出来，正常起播走下面的 -ss（实测 20 帧全出）；
        // 只有文件刚建、还读不到时长时才会落到 seek_tail，而 fMP4 没有全局索引，
        // -sseof 会硬读尾部那半片 —— 这种情况下从头顺序读，帧干净且不报 NAL 错误。
        let is_mp4 = is_mp4_file(&file);
        if offset > 0.5 {
            cmd.args(["-ss", &format!("{offset:.2}")]);
        } else if seek_tail && !is_mp4 {
            cmd.args(["-sseof", "-2"]);
        }
        cmd.arg("-i")
            .arg(&file)
            .args([
                "-an", "-sn", "-vf", &vf, "-f", "rawvideo", "-pix_fmt", "rgba", "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(mut out) = child.stdout.take() {
                    let tx = self.tx.clone();
                    std::thread::spawn(move || {
                        let mut buf = vec![0u8; frame_bytes];
                        loop {
                            match out.read_exact(&mut buf) {
                                // 队列满了就丢这一帧，宁可掉帧也不让解码线程堵住
                                Ok(()) => {
                                    let _ = tx.try_send(buf.clone());
                                }
                                Err(_) => break,
                            }
                        }
                    });
                }
                self.proc = Some(child);
                // 声音从同一位置起播，两边都靠 -re 压着速率，天然对得上
                if let Some(a) = &mut self.audio {
                    a.set_volume(self.volume);
                    a.play(&file, offset);
                }
                self.state = State::Playing;
                self.error = None;
            }
            Err(e) => {
                self.state = State::Failed;
                self.error = Some(format!("启动 ffmpeg 失败：{e}"));
            }
        }
    }

    /// 当前文件播完：有下一个就接着播，没有就等新数据
    fn on_eof(&mut self) {
        if self.idx + 1 < self.files.len() {
            self.idx += 1;
            self.spawn(0.0);
        } else {
            self.eof_at_size = self
                .files
                .get(self.idx)
                .and_then(|f| std::fs::metadata(f).ok())
                .map(|m| m.len())
                .unwrap_or(0);
            self.state = State::Waiting;
        }
    }

    /// 进度条拖动：从指定秒数重开当前切片（声音也一起对上）
    pub fn seek(&mut self, t: f64) {
        if self.files.is_empty() {
            return;
        }
        self.spawn(t.max(0.0));
    }

    /// 回到最新：切到最后一个切片，跳到实时位置。拖回去看完历史用这个追回来。
    pub fn jump_to_live(&mut self) {
        self.refresh_files();
        let Some(last) = self.files.len().checked_sub(1) else {
            return;
        };
        self.idx = last;
        let file = self.files[last].clone();
        match live_start_if(&self.ffmpeg, &file, is_writing(&file)) {
            (Some(o), _) => self.spawn(o),
            (None, true) => {
                self.tail_once = true;
                self.spawn(0.0);
            }
            _ => {
                // 已停录的老文件：最后 2 秒就是结尾
                let d = self.dur;
                if d > 2.0 {
                    self.spawn(d - 2.0);
                } else {
                    self.spawn(0.0);
                }
            }
        }
    }

    pub fn toggle_pause(&mut self) {
        match self.state {
            State::Playing => {
                // 暂停要停在最后一帧上，不能把上屏链路一起拆了
                self.pause_keep_frame();
                self.state = State::Paused;
            }
            State::Paused => {
                // 从暂停位置直接接上；往回倒 1 秒只会让边录边播的延迟多一秒
                let offset = self.played.max(0.0);
                self.spawn(offset);
            }
            State::Waiting => {
                self.refresh_files();
                if self.idx + 1 < self.files.len() {
                    self.idx += 1;
                    self.spawn(0.0);
                } else {
                    self.spawn(0.0);
                }
            }
            State::Failed => {}
        }
    }

    /// 收帧：只留最新一帧，积压的直接丢掉。返回这一轮有没有新帧。
    fn pump(&mut self) -> bool {
        // 硬解路径：帧是显存里的纹理，直接递给上屏器，不经过 self.pending
        #[cfg(windows)]
        if let Some(g) = self.gpu.as_ref() {
            let mut latest = None;
            while let Ok(f) = g.rx.try_recv() {
                latest = Some(f);
            }
            return match latest {
                Some(f) => {
                    self.frames += 1;
                    self.played += 1.0 / self.fps;
                    if let Some(v) = self.gview.as_ref() {
                        v.push(f);
                    }
                    true
                }
                None => false,
            };
        }
        let mut latest = None;
        while let Ok(f) = self.rx.try_recv() {
            latest = Some(f);
        }
        match latest {
            Some(buf) => {
                self.frames += 1;
                self.played += 1.0 / self.fps;
                self.pending = Some(buf);
                true
            }
            None => false,
        }
    }

    /// 解码进程退出 → 接下一个切片；顺带定期扫盘发现新切片。
    /// 跟界面无关，单测可以直接调。
    fn poll_state(&mut self) {
        let rust_done = self.rust.as_ref().map(|r| r.finished()).unwrap_or(false);
        #[cfg(windows)]
        let gpu_done = self.gpu.as_ref().map(|g| g.pb.finished()).unwrap_or(false);
        #[cfg(not(windows))]
        let gpu_done = false;
        let exited = rust_done
            || gpu_done
            || matches!(self.proc.as_mut().map(|c| c.try_wait()), Some(Ok(Some(_))));
        if exited {
            self.rust = None;
            #[cfg(windows)]
            {
                self.gpu = None;
            }
            self.proc = None;
            self.on_eof();
        }

        if self.last_scan.elapsed() >= SCAN_EVERY {
            self.last_scan = Instant::now();
            self.refresh_files();
            self.poll_writing();
        }

        // 续播判定单独走 500ms：扫盘 2 秒一次，拿它当节流会白白多出一整拍延迟
        if self.state == State::Waiting && self.last_lag_check.elapsed() >= LAG_CHECK_EVERY {
            self.last_lag_check = Instant::now();
            if self.idx + 1 < self.files.len() {
                // 切片刚落盘就能接上
                self.idx += 1;
                self.spawn(0.0);
            } else if let Some(f) = self.files.get(self.idx).cloned() {
                // 同一个文件还在写：落后够 LIVE_LAG_SECS 秒就续播
                if let Ok(meta) = std::fs::metadata(&f) {
                    let writing = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .map(|d| d.as_secs() < 30)
                        .unwrap_or(false);
                    if writing && self.lag_seconds(meta.len()) >= LIVE_LAG_SECS {
                        // 从上次播到的位置接着播。往回倒 1 秒是白送的延迟，不倒了
                        self.spawn(self.played.max(0.0));
                    }
                }
            }
        }
    }

    /// 文件比「上次追上进度那一刻」多长出来的字节，按码率换算成落后几秒。
    /// 用秒而不是固定字节，是为了不被码率带偏：4MB 在 1.4Mbps 上是 24 秒，
    /// 在 8Mbps 的 4K 流上只有 4 秒。
    fn lag_seconds(&self, len: u64) -> f64 {
        lag_seconds(len, self.eof_at_size, self.bytes_per_sec)
    }

    /// 正在录的切片会一直变长。现实世界的直播跟墙上时钟 1:1 走，
    /// 所以不需要任何码率换算：只要这一片还在写，就按真实流逝时间持续往上加。
    /// 每 1 秒结算一次（不是每 2 秒加 2 秒），进度条是平滑爬的；
    /// 文件不再变大（这一片写完了）时，跑一次 ffprobe 拿到精确总长做校准。
    fn tick_duration(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.dur_tick).as_secs_f64();
        // 每帧只到这儿：一次时间比较（纳秒级），不满 1 秒直接走人
        if dt < 1.0 {
            return;
        }
        self.dur_tick = now;
        if !self.dur_live {
            return;
        }
        // 窗口最小化/掉帧久了会攒出很大的 dt，那就一次补上，但别信太离谱的值
        if dt.is_finite() && dt < 120.0 {
            self.dur += dt;
        }
    }

    /// 每 2 秒查一次文件还在不在变大（stat 一次，微秒级）
    fn poll_writing(&mut self) {
        let Some(f) = self.files.get(self.idx).cloned() else {
            return;
        };
        let Ok(meta) = std::fs::metadata(&f) else {
            return;
        };
        let size = meta.len();
        if size > self.dur_ref_size {
            self.dur_ref_size = size;
            self.dur_live = true;
            self.dur_calibrated = false;
        } else if self.dur_live {
            // 刚刚停止写入：用 ffprobe 的真实总长校准一次，之后不再动
            self.dur_live = false;
            if !self.dur_calibrated {
                if let Some(d) = probe_duration(&self.ffmpeg, &f)
                    && d > 0.0
                {
                    self.dur = d;
                }
                self.dur_calibrated = true;
            }
        }
        self.dur_log();
    }

    /// 调试用：设 RS_DUR_DEBUG=1 时把时长状态追加到 %TEMP%\rs_dur.log
    fn dur_log(&self) {
        if std::env::var_os("RS_DUR_DEBUG").is_none() {
            return;
        }
        use std::io::Write;
        let path = std::env::temp_dir().join("rs_dur.log");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(
                f,
                "played={:.1} dur={:.1} size={} {}",
                self.played,
                self.dur,
                self.dur_ref_size,
                if self.dur_calibrated {
                    "calibrated"
                } else {
                    "live"
                }
            );
        }
    }

    pub fn tick(&mut self, ctx: &egui::Context) {
        self.pump();
        // 后台建解码器失败（没装对应的解码器扩展）→ 退回纯软解
        #[cfg(windows)]
        if let Some(e) = self.gpu.as_ref().and_then(|g| g.pb.take_error()) {
            self.gpu = None;
            self.error = Some(format!("硬解没起来，已退回纯 Rust：{e}"));
            let at = self.played.max(0.0);
            self.spawn(at);
        }
        // 上屏链路自己报错（没扩展 / 注册失败）→ 整场退回纯软解，别让用户对着黑屏
        #[cfg(windows)]
        if self.gview.as_ref().map(|v| v.失败了吗()).unwrap_or(false) {
            set_gpu_off();
            self.gpu = None;
            self.error = Some("这台机器上不了零拷贝上屏，已退回纯 Rust 解码".into());
            let at = self.played.max(0.0);
            self.spawn(at);
        }
        self.tick_duration();
        // 弹幕跟着当前这一片走：换片自动重读，内容按 500ms 增量拉
        if let Some(f) = self.files.get(self.idx).cloned() {
            self.dm.sync(&f);
            self.dm.pump();
        }
        if let Some(buf) = self.pending.take() {
            let (w, h) = (self.frame_w, self.frame_h);
            if w > 0 && h > 0 && buf.len() == w * h * 4 {
                let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &buf);
                match &mut self.tex {
                    // 换分辨率时纹理要重建，尺寸对不上就直接丢掉旧的
                    Some(t) if t.size() == [w, h] => t.set(img, egui::TextureOptions::LINEAR),
                    _ => {
                        self.tex = Some(ctx.load_texture(
                            "rs-player-frame",
                            img,
                            egui::TextureOptions::LINEAR,
                        ))
                    }
                }
            }
        }

        self.poll_state();

        if self.state == State::Playing {
            // 按帧驱动：有新帧就该尽快出。间隔跟着源帧率走，30fps 的片不用 16ms 空转
            let ms = (1000.0 / self.fps).clamp(4.0, 100.0);
            ctx.request_repaint_after(Duration::from_millis(ms.round() as u64));
        }
    }

    /// 画窗口，返回 false 表示用户关掉了
    pub fn ui(&mut self, ctx: &egui::Context, overlay_alpha: f32) -> bool {
        let mut open = true;
        let mut act = Acts::default();
        let title = format!("{} · 播放", self.title);
        egui::Window::new(title)
            .id(egui::Id::new("rs_player_window"))
            .default_size([700.0, 480.0])
            // 别把最小宽度设大：竖屏源要无黑边就得能把窗口拉到很窄
            .min_size([160.0, 180.0])
            .resizable(true)
            .open(&mut open)
            .show(ctx, |ui| self.draw(ui, overlay_alpha, &mut act));

        self.apply_actions(act);
        if self.handle_keys(ctx) {
            open = false;
        }
        open
    }

    /// 独立 OS 窗口（viewport）入口：没有 Window 外框，画面直接铺满整窗。
    /// 返回 false 表示窗口要关（Esc 或点了关闭按钮）。
    pub fn ui_viewport(&mut self, ctx: &egui::Context, overlay_alpha: f32) -> bool {
        let mut act = Acts::default();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::from_gray(18)))
            .show(ctx, |ui| self.draw(ui, overlay_alpha, &mut act));
        self.apply_actions(act);
        !self.handle_keys(ctx)
    }

    /// 把当前时间窗里的弹幕画到画面上。
    ///
    /// 时间基准是 `played`，而 XML 里的 `p` 也是相对本片开头，两者本来就同一标尺，
    /// 所以边录边播时画面落后多少、弹幕就跟着落后多少，不用额外校正。
    fn draw_danmaku(&self, painter: &egui::Painter, rect: egui::Rect, bar_reserved: f32) {
        const LIFE: f64 = 9.0;
        let now = self.played;
        if now <= 0.0 || rect.width() < 80.0 || rect.height() < 60.0 {
            return;
        }
        let items = self.dm.window(now - LIFE, now);
        if items.is_empty() {
            return;
        }

        let p = painter.with_clip_rect(rect);
        let fs = (rect.height() / 28.0).clamp(14.0, 28.0);
        let line_h = fs * 1.45;
        // 滚动弹幕从画面顶部往下排：底部常压着字幕和贴片，顶部的画面最干净。
        // 第一行留给 mode 5（顶部固定弹幕），滚动从第二行开始。
        let lanes = ((rect.height() * 0.45) / line_h).floor().max(1.0) as usize;
        let top = rect.top() + 6.0;
        let scroll_top = top + line_h;
        // 用户调的透明度，文字和描边一起乘
        let alpha = self.dm_alpha.clamp(0.05, 1.0);

        // 固定弹幕（mode 4 底部 / 5 顶部）单独画一遍：它们不横移，但同一条时间窗里
        // 常积着好几条，全画在同一个点上会糊成一坨，所以按「新的贴底、旧的往上顶」排。
        // 底部这批还要让开控制条浮层（bar_reserved 是浮层此刻实际压住的高度）。
        let mut fixed: Vec<&crate::dm_overlay::DmItem> = items
            .iter()
            .filter(|it| it.mode == 4 || it.mode == 5)
            .collect();
        fixed.sort_by(|a, b| b.t.total_cmp(&a.t));
        let mut nth_bottom = 0usize;
        let mut nth_top = 0usize;
        for it in &fixed {
            let age = now - it.t;
            let fade = if age > LIFE - 0.8 {
                ((LIFE - age) / 0.8).clamp(0.0, 1.0) as f32
            } else {
                1.0
            };
            let color = it.color.gamma_multiply(fade * alpha);
            let shadow = egui::Color32::from_black_alpha((200.0 * fade * alpha) as u8);
            let font = egui::FontId::proportional(fs);
            let nth = if it.mode == 5 {
                let n = nth_top.min(lanes.saturating_sub(1));
                nth_top += 1;
                n
            } else {
                let n = nth_bottom.min(lanes.saturating_sub(1));
                nth_bottom += 1;
                n
            };
            let pos = egui::pos2(
                rect.center().x,
                fixed_danmaku_y(rect, bar_reserved, top, line_h, it.mode, nth),
            );
            p.text(
                pos + egui::vec2(1.0, 1.0),
                egui::Align2::CENTER_BOTTOM,
                &it.text,
                font.clone(),
                shadow,
            );
            p.text(pos, egui::Align2::CENTER_BOTTOM, &it.text, font, color);
        }

        for it in items {
            // 固定弹幕上面已经画过了
            if it.mode == 4 || it.mode == 5 {
                continue;
            }
            let age = now - it.t;
            if age < 0.0 || age > LIFE {
                continue;
            }
            let fade = if age > LIFE - 0.8 {
                ((LIFE - age) / 0.8).clamp(0.0, 1.0) as f32
            } else {
                1.0
            };
            let color = it.color.gamma_multiply(fade * alpha);
            // 先描一层黑再画本色，浅色画面里也看得清
            let shadow = egui::Color32::from_black_alpha((200.0 * fade * alpha) as u8);
            let font = egui::FontId::proportional(fs);

            // 滚动弹幕：9 秒正好走完「屏幕宽 + 自身宽」
            let tw = estimate_text_width(&it.text, fs);
            let prog = (age / LIFE) as f32;
            let x = rect.right() - prog * (rect.width() + tw);
            let lane = ((it.t * 7.0).abs() as usize) % lanes;
            let y = scroll_top + lane as f32 * line_h;
            let pos = egui::pos2(x, y);
            p.text(
                pos + egui::vec2(1.0, 1.0),
                egui::Align2::LEFT_BOTTOM,
                &it.text,
                font.clone(),
                shadow,
            );
            p.text(pos, egui::Align2::LEFT_BOTTOM, &it.text, font, color);
        }
    }

    /// 画面 + 底部浮层：窗口模式和独立窗口模式共用这一套
    fn draw(&mut self, ui: &mut egui::Ui, overlay_alpha: f32, act: &mut Acts) {
        let ctx = ui.ctx().clone();
        let tex_id = self.tex.as_ref().map(|t| t.id());
        // 硬解路径：不需要 CPU 上传的纹理，改成在 GL 阶段插一段自己的绘制
        #[cfg(windows)]
        let gpu_view = self.gview.as_ref().map(Arc::clone);
        // 画面吃满整个窗口：控制条改成浮在画面底部的半透明层，不再挤压画面高度
        let full = ui.available_rect_before_wrap();
        let (rect, _) = ui.allocate_exact_size(full.size(), egui::Sense::hover());
        // 只在鼠标靠近底部时弹出（不再一进窗口就冒出来）；离开后保持 1.2 秒再淡出，
        // 免得鼠标从画面中间扫过时控制条乱闪。
        //
        // 提前到这里算，是因为底部固定弹幕要让开浮层的高度。`animate_bool_with_time`
        // 每帧只能推进一次，算两遍动画会走两步，所以下面直接复用这几个值。
        let compact = rect.height() < 220.0 || rect.width() < 420.0;
        let bar_h = if compact { 50.0 } else { 66.0 };
        let hot = egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.bottom() - (bar_h + 70.0)),
            rect.max,
        );
        let hovered = ctx.pointer_hover_pos().is_some_and(|p| hot.contains(p));
        let hold_id = egui::Id::new("rs_player_bar_hold");
        let now = ctx.input(|i| i.time);
        if hovered {
            ctx.memory_mut(|m| m.data.insert_temp(hold_id, now));
        }
        let last = ctx
            .memory(|m| m.data.get_temp::<f64>(hold_id))
            .unwrap_or(0.0);
        let keep = now - last < 1.2;
        let bar_vis =
            ctx.animate_bool_with_time(egui::Id::new("rs_player_bar_vis"), hovered || keep, 0.22);
        // 浮层此刻实际压住的高度：完全收起时是 0，弹幕就能贴到底
        let bar_reserved = bar_h * bar_vis;
        {
            let painter = ui.painter();
            painter.rect_filled(rect, 4.0, egui::Color32::from_gray(18));
            let (dw, dh) = if self.keep_aspect {
                fit(
                    rect.width(),
                    rect.height(),
                    self.frame_w.max(1) as f32,
                    self.frame_h.max(1) as f32,
                )
            } else {
                (rect.width(), rect.height())
            };
            let draw = egui::Rect::from_center_size(rect.center(), egui::vec2(dw, dh));
            #[cfg(windows)]
            let mut drawn = false;
            #[cfg(not(windows))]
            let drawn = false;
            #[cfg(windows)]
            if let Some(view) = gpu_view
                && (self.gpu.is_some() || view.has_frame())
            {
                let gv = Arc::clone(&view);
                painter.add(egui::PaintCallback {
                    rect: draw,
                    callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |info, painter| {
                        gv.paint(info, painter)
                    })),
                });
                drawn = true;
            }
            if !drawn {
                if let Some(id) = tex_id {
                    painter.image(
                        id,
                        draw,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                } else {
                    painter.text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "等待画面…",
                        egui::FontId::proportional(14.0),
                        egui::Color32::GRAY,
                    );
                }
            }
            // 弹幕压在画面上：只画播放进度对得上的那一批
            if self.show_danmaku {
                self.draw_danmaku(painter, rect, bar_reserved);
            }
            // 状态提示贴右上角：不占底栏的位置，底栏才能在窄窗口里保持一行
            let hint = match self.state {
                State::Waiting => Some(if self.files.is_empty() {
                    format!(
                        "{} 里还没有这个房间的录制文件，正在等待…",
                        self.dir.display()
                    )
                } else if self.current_is_writing() {
                    "已追上录制进度，等下一个切片…".to_string()
                } else {
                    "播放完毕".to_string()
                }),
                State::Failed => self.error.clone(),
                _ => None,
            };
            if let Some(h) = hint {
                let p = painter.with_clip_rect(rect.shrink(6.0));
                p.text(
                    egui::pos2(rect.right() - 8.0, rect.top() + 8.0),
                    egui::Align2::RIGHT_TOP,
                    h,
                    egui::FontId::proportional(12.0),
                    egui::Color32::from_gray(175),
                );
            }
        }

        // 右侧弹幕评论栏：和底栏共用同一个不透明度（overlay_alpha）。
        // 开合动画每帧只能推一次，算完直接给下面用。
        let list_vis =
            ctx.animate_bool_with_time(egui::Id::new("rs_dm_list_vis"), self.show_dm_list, 0.18);
        if list_vis > 0.002 {
            // 底栏弹出来时把列表底边让上去，免得按钮压着最后几行
            let view = crate::dm_panel::View {
                track: &self.dm,
                played: self.played,
                alpha: overlay_alpha,
                vis: list_vis,
            };
            let bottom = rect.bottom() - 6.0 - bar_reserved;
            if let Some(t) = crate::dm_panel::draw(ui, rect, rect.top() + 6.0, bottom, &view) {
                act.seek_to = Some(t);
            }
            // 动画没走完要继续要帧，不然停下输入后卡片会卡在半透明
            if list_vis < 0.999 {
                ctx.request_repaint();
            }
        }

        if !hovered && (keep || bar_vis > 0.002) {
            // 保持期靠定时帧续命；保持期结束后淡出动画还没走完也要继续要帧，
            // 否则没有输入事件时 egui 不会重绘，浮层会卡在半透明状态不消失
            let wait = if keep { 120 } else { 40 };
            ctx.request_repaint_after(std::time::Duration::from_millis(wait));
        }
        if bar_vis > 0.002 {
            let bar =
                egui::Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - bar_h), rect.max);
            let a = (overlay_alpha.clamp(0.0, 1.0) * 255.0 * bar_vis) as u8;
            ui.painter()
                .rect_filled(bar, 0.0, egui::Color32::from_black_alpha(a));
            ui.painter().line_segment(
                [
                    egui::pos2(bar.left(), bar.top()),
                    egui::pos2(bar.right(), bar.top()),
                ],
                egui::Stroke::new(
                    1.0_f32,
                    egui::Color32::from_black_alpha((a as u32 * 3 / 4) as u8),
                ),
            );
            ui.scope_builder(
                egui::UiBuilder::new().max_rect(bar.shrink2(egui::vec2(10.0, 5.0))),
                |ui| {
                    ui.multiply_opacity(bar_vis);
                    ui.set_clip_rect(bar);
                    // 浮层压在画面上，固定一套暗底高对比控件色，免得浅色主题下按钮糊成一片
                    {
                        let v = ui.visuals_mut();
                        v.override_text_color = Some(egui::Color32::from_gray(232));
                        v.widgets.inactive.bg_fill = egui::Color32::from_gray(62);
                        v.widgets.inactive.fg_stroke.color = egui::Color32::from_gray(228);
                        v.widgets.hovered.bg_fill = egui::Color32::from_gray(92);
                        v.widgets.hovered.fg_stroke.color = egui::Color32::WHITE;
                        v.widgets.active.bg_fill = egui::Color32::from_gray(114);
                        v.widgets.active.fg_stroke.color = egui::Color32::WHITE;
                    }
                    // 进度条自己画：主题把控件底色压得很暗，用 egui 自带 Slider 只剩一个圆点，
                    // 看不出"条"。这里画轨道 + 已播填充 + 圆手柄，拖动时只更新预览，松手才 seek。
                    let dur = self.dur.max(self.played + 1.0).max(1.0);
                    let bar_w = (ui.available_width() - 10.0).max(120.0);
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(bar_w, 18.0),
                        egui::Sense::click_and_drag(),
                    );
                    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                    let mut shown = self.played.clamp(0.0, dur);
                    if let Some(p) = resp.interact_pointer_pos()
                        && (resp.dragged() || resp.clicked())
                    {
                        let f =
                            ((p.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0) as f64;
                        shown = f * dur;
                        if resp.drag_stopped() || resp.clicked() {
                            act.seek_to = Some(shown);
                        }
                    }
                    let track =
                        egui::Rect::from_center_size(rect.center(), egui::vec2(rect.width(), 6.0));
                    let painter = ui.painter();
                    // selection.bg_fill 在主题里就是背景色，用它等于没画，改用上扬色
                    let accent = ui.visuals().selection.stroke.color;
                    painter.rect_filled(track, 3.0, egui::Color32::from_gray(58));
                    let frac = (shown / dur).clamp(0.0, 1.0) as f32;
                    if frac > 0.001 {
                        painter.rect_filled(
                            egui::Rect::from_min_size(
                                track.min,
                                egui::vec2(track.width() * frac, track.height()),
                            ),
                            3.0,
                            accent,
                        );
                    }
                    let knob = if resp.hovered() || resp.dragged() {
                        7.0
                    } else {
                        5.5
                    };
                    painter.circle_filled(
                        egui::pos2(track.left() + track.width() * frac, track.center().y),
                        knob,
                        egui::Color32::from_gray(235),
                    );
                    if compact {
                        // 又矮又窄时只留最要紧的三样：暂停、时间、回到最新
                        ui.horizontal(|ui| {
                            let label = if self.state == State::Paused {
                                "▶"
                            } else {
                                "⏸"
                            };
                            if ui.button(label).clicked() {
                                act.toggle = true;
                            }
                            let total = if self.dur > 0.0 {
                                format!("{:.0} / {:.0} 秒", self.played, self.dur)
                            } else {
                                format!("{:.0} 秒", self.played)
                            };
                            ui.label(total);
                            let dm = if self.show_danmaku { "弹✓" } else { "弹" };
                            if ui.button(dm).on_hover_text("弹幕开 / 关").clicked() {
                                self.show_danmaku = !self.show_danmaku;
                            }
                            let lb = if self.show_dm_list { "栏✓" } else { "栏" };
                            if ui.button(lb).on_hover_text("弹幕评论栏").clicked() {
                                self.show_dm_list = !self.show_dm_list;
                            }
                            if ui.button("⏭").on_hover_text("回到最新").clicked() {
                                act.jump_live = true;
                            }
                        });
                    } else {
                        ui.horizontal_wrapped(|ui| {
                            let label = if self.state == State::Paused {
                                "▶ 继续"
                            } else {
                                "⏸ 暂停"
                            };
                            if ui.button(label).clicked() {
                                act.toggle = true;
                            }
                            if ui
                                .button("⏭ 回到最新")
                                .on_hover_text("跳到最后一个切片的实时位置")
                                .clicked()
                            {
                                act.jump_live = true;
                            }
                            let total = if self.dur > 0.0 {
                                format!("{:.0} / {:.0} 秒", self.played, self.dur)
                            } else {
                                format!("{:.0} 秒", self.played)
                            };
                            ui.label(total);
                            ui.label(format!("{}/{}", self.idx + 1, self.files.len().max(1)))
                                .on_hover_text("第几个切片 / 共几个");
                            if self.audio.is_some() {
                                let mut v = self.volume;
                                // 只给这个滑块换一套亮一点的控件色，主题里的底色太暗，轨道看不见
                                ui.scope(|ui| {
                                    let vis = ui.visuals_mut();
                                    vis.widgets.inactive.bg_fill = egui::Color32::from_gray(72);
                                    vis.widgets.hovered.bg_fill = egui::Color32::from_gray(100);
                                    vis.widgets.active.bg_fill = egui::Color32::from_gray(126);
                                    vis.widgets.inactive.fg_stroke.color =
                                        egui::Color32::from_gray(210);
                                    vis.widgets.hovered.fg_stroke.color = egui::Color32::WHITE;
                                    if ui
                                        .add(
                                            egui::Slider::new(&mut v, 0.0..=1.0)
                                                .show_value(false)
                                                .text("音量"),
                                        )
                                        .changed()
                                    {
                                        act.new_vol = Some(v);
                                    }
                                });
                            }
                            let mut q = self.quality;
                            ui.checkbox(&mut self.show_danmaku, "弹幕")
                                .on_hover_text("按播放进度叠加同名 .xml 里的弹幕（快捷键 D）");
                            // 一点就开、再点就收，状态就存在 show_dm_list 里
                            let list_label = if self.show_dm_list {
                                "弹幕栏 ✓"
                            } else {
                                "弹幕栏"
                            };
                            if ui
                                .button(list_label)
                                .on_hover_text("右侧带时间的弹幕评论栏，点一条跳到那一刻")
                                .clicked()
                            {
                                self.show_dm_list = !self.show_dm_list;
                            }
                            // 弹幕透明度：调低了弹幕就淡成水印，不挡画面
                            let mut a = self.dm_alpha;
                            if ui
                                .add(
                                    egui::Slider::new(&mut a, 0.15..=1.0)
                                        .show_value(false)
                                        .text("弹幕浓度"),
                                )
                                .on_hover_text("弹幕不透明度，往左拖更淡")
                                .changed()
                            {
                                self.dm_alpha = a;
                            }
                            ui.checkbox(&mut self.keep_aspect, "保持比例")
                                .on_hover_text(
                                    "不勾就跟着窗口比例铺满，勾上按源比例居中（可能留黑边）",
                                );
                            egui::ComboBox::from_id_salt("rs_quality")
                                .width(104.0)
                                .selected_text(q.label())
                                .show_ui(ui, |ui| {
                                    for opt in [Quality::P360, Quality::P720, Quality::Source] {
                                        if ui.selectable_label(q == opt, opt.label()).clicked() {
                                            q = opt;
                                        }
                                    }
                                });
                            if q != self.quality {
                                act.new_quality = Some(q);
                            }
                        });
                    }
                },
            );
        }
    }

    /// 播放窗开着时的键盘操作：空格暂停/继续、← → 各 10 秒、Esc 关窗。返回 true 表示要关窗
    fn handle_keys(&mut self, ctx: &egui::Context) -> bool {
        if ctx.wants_keyboard_input() {
            return false;
        }
        let none = egui::Modifiers::default();
        let (space, left, right, esc, dm_key) = ctx.input_mut(|i| {
            let space = i.consume_key(none, egui::Key::Space);
            let left = i.consume_key(none, egui::Key::ArrowLeft);
            let right = i.consume_key(none, egui::Key::ArrowRight);
            let esc = i.consume_key(none, egui::Key::Escape);
            // D 键开关弹幕：挡视线的时候一把关掉，不用去翻设置
            let dm_key = i.consume_key(none, egui::Key::D);
            (space, left, right, esc, dm_key)
        });
        if space {
            self.toggle_pause();
        }
        if left {
            let t = (self.played - 10.0).max(0.0);
            self.seek(t);
        }
        if right {
            self.seek(self.played + 10.0);
        }
        if dm_key {
            self.show_danmaku = !self.show_danmaku;
        }
        esc
    }

    fn apply_actions(&mut self, act: Acts) {
        if act.toggle {
            self.toggle_pause();
        }
        if let Some(v) = act.new_vol {
            self.set_volume(v);
        }
        if let Some(t) = act.seek_to {
            self.seek(t);
        }
        if act.jump_live {
            self.jump_to_live();
        }
        if let Some(q) = act.new_quality {
            self.quality = q;
            // 换档原地重开当前文件，接着刚才的位置播，不从 0 开始
            let at = self.played;
            self.spawn(at);
        }
    }
}

/// 一帧里收集到的用户操作，渲染完再统一执行（避免渲染时改状态）
#[derive(Default)]
struct Acts {
    toggle: bool,
    new_vol: Option<f32>,
    new_quality: Option<Quality>,
    seek_to: Option<f64>,
    jump_live: bool,
}

/// 粗略估文字宽度：中文按一个字宽、ASCII 按 0.55。只用来定滚动起点，不用精确。
fn estimate_text_width(s: &str, fs: f32) -> f32 {
    s.chars()
        .map(|c| if c.is_ascii() { fs * 0.55 } else { fs })
        .sum()
}

/// 固定弹幕（mode 4 底部 / 5 顶部）的基线，配合 `Align2::CENTER_BOTTOM` 用。
///
/// 底部固定弹幕原来一律贴在 `rect.bottom() - 10`，而控制条是浮在画面底部的半透明层
/// （高 50 或 66 像素、在弹幕之后绘制），于是一条也看不见——真聊天恰好全是 mode 4，
/// 表现就是「弹幕只显示『进来了』」。所以这里把浮层此刻实际占的高度 `bar_reserved`
/// 减掉，浮层收起时传 0，弹幕就回到贴底位置。
///
/// `nth` 是从新往旧数的位置：同一时间窗里常有几条固定弹幕并存，越老的越往上顶（顶部
/// 那批则往下错开），免得全糊在同一个像素上。
fn fixed_danmaku_y(
    rect: egui::Rect,
    bar_reserved: f32,
    top: f32,
    line_h: f32,
    mode: i64,
    nth: usize,
) -> f32 {
    let nth = nth as f32;
    if mode == 5 {
        // 顶部固定：第一行留给它自己，往下堆
        top + line_h * (1.0 + nth)
    } else {
        // 底部固定：贴底 10px，再让开浮层；堆太多时兜住，别跑到画面外
        (rect.bottom() - 10.0 - bar_reserved - line_h * nth).max(rect.top() + line_h)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.kill_proc();
    }
}

fn fit(max_w: f32, max_h: f32, src_w: f32, src_h: f32) -> (f32, f32) {
    if max_w <= 0.0 || max_h <= 0.0 {
        return (src_w, src_h);
    }
    let s = (max_w / src_w).min(max_h / src_h).max(0.1);
    (src_w * s, src_h * s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 画质档 + 后端 → ffmpeg 参数。规则由实测得出，这里把它钉住：
    /// 源尺寸时硬解没有收益（0.58 → 0.62），同尺寸套 scale_cuda 也不赚。
    #[test]
    fn build_chain_picks_hw_only_when_downscaling() {
        // 源画质：即使有 N 卡也不带 -hwaccel
        let (pre, vf, w, h) = build_chain(Some((1920, 1080)), None, 60.0, HwBackend::Cuda);
        assert!(pre.is_empty(), "源画质不该带硬解参数：{pre:?}");
        assert_eq!((w, h), (1920, 1080));
        assert!(!vf.contains("cuda"), "源画质不该出现 cuda：{vf}");
        assert!(vf.contains("fps=60"), "帧率要带进滤镜：{vf}");

        // 720p 档 + 有 N 卡：硬解 + 显卡缩放 + 回读转 RGBA
        let (pre, vf, w, h) = build_chain(Some((1920, 1080)), Some(720), 60.0, HwBackend::Cuda);
        assert_eq!(
            pre,
            vec!["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]
        );
        assert_eq!((w, h), (1280, 720));
        assert!(vf.starts_with("scale_cuda=1280:720"), "实际 {vf}");
        assert!(
            vf.contains("hwdownload,format=nv12"),
            "回读必须显式写：{vf}"
        );
        assert!(vf.ends_with("format=rgba"), "实际 {vf}");

        // 同一档位但没有 N 卡：退回纯 CPU 缩放，绝不能残留 cuda 参数
        let (pre, vf, ..) = build_chain(Some((1920, 1080)), Some(720), 60.0, HwBackend::None);
        assert!(pre.is_empty());
        assert!(!vf.contains("cuda"), "没有 N 卡不能出现 cuda：{vf}");
        assert!(vf.starts_with("scale=1280:720"));
    }

    /// 档位必须构造时就记住。房间列表是"起播前"把档位传进来的，
    /// 如果只想着起播后再赋 quality，命令行早按原尺寸发出去了（实测踩过：
    /// RS_AUTO_PLAY=房间:720 打出来的还是 scale=1920:1080）。
    #[test]
    fn start_with_keeps_requested_quality() {
        let p = Player::start_with(
            PathBuf::from("ffmpeg-not-here.exe"),
            PathBuf::from("."),
            Vec::new(),
            "档位".to_string(),
            None,
            Quality::P720,
        );
        assert_eq!(p.quality, Quality::P720);
        let q = Player::start(
            PathBuf::from("ffmpeg-not-here.exe"),
            PathBuf::from("."),
            Vec::new(),
            "默认".to_string(),
            None,
        );
        assert_eq!(q.quality, Quality::Source, "不指定档位时仍按原始分辨率");
    }

    /// 核显兜底：只借 d3d11va 解码，缩放留给 CPU。
    /// 不能用 scale_d3d11（这版 ffmpeg 建不了帧）也不能用 scale_d3d12（画质 25dB）。
    #[test]
    fn build_chain_d3d11_decodes_only() {
        let (pre, vf, w, h) = build_chain(Some((1920, 1080)), Some(720), 60.0, HwBackend::D3d11);
        assert_eq!(pre, vec!["-hwaccel", "d3d11va"]);
        assert_eq!((w, h), (1280, 720));
        assert!(
            vf.starts_with("scale=1280:720"),
            "缩放要用 CPU 的 scale：{vf}"
        );
        assert!(!vf.contains("d3d11"), "滤镜链里不该出现 d3d11 缩放：{vf}");
        assert!(!vf.contains("cuda"), "不能混进 cuda 参数：{vf}");
        assert!(vf.ends_with("fps=60"), "实际 {vf}");

        // 源尺寸下 d3d11va 更费 CPU（0.58 → 0.62），所以同样只在缩小时启用
        let (pre, vf, ..) = build_chain(Some((1920, 1080)), None, 60.0, HwBackend::D3d11);
        assert!(pre.is_empty(), "源尺寸不该带 d3d11va：{pre:?}");
        assert!(!vf.contains("d3d11va"));
    }

    /// 宽度必须取偶：YUV420 的色度平面按 2 采样，奇数宽会让 ffmpeg 直接报错
    #[test]
    fn build_chain_keeps_width_even() {
        // 1080×1920 竖屏缩到高 720：1080*720/1920 = 405 → 404
        let (_, vf, w, h) = build_chain(Some((1080, 1920)), Some(720), 30.0, HwBackend::None);
        assert_eq!(w % 2, 0, "宽度必须是偶数，实际 {w}");
        assert_eq!(h, 720);
        assert!(vf.contains("scale=404:720"), "实际 {vf}");

        // 3840×2160 缩到 360：3840*360/2160 = 640，本来就是偶数
        let (_, _, w2, _) = build_chain(Some((3840, 2160)), Some(360), 60.0, HwBackend::None);
        assert_eq!(w2, 640);
    }

    /// 探不到源分辨率时不能算出 0 尺寸：frame_bytes 会变 0，读帧线程就会空转
    #[test]
    fn build_chain_falls_back_when_probe_fails() {
        let (pre, vf, w, h) = build_chain(None, Some(720), 60.0, HwBackend::Cuda);
        assert!(pre.is_empty(), "探不到尺寸时不该硬解");
        assert_eq!((w, h), (640, 360));
        assert!(vf.contains("pad=640:360"), "实际 {vf}");
    }

    /// 后端探测在测试里必须直接返回 None：跑测试不该去初始化显卡驱动
    #[test]
    fn pick_backend_is_inert_in_tests() {
        let ff = Path::new("ffmpeg");
        assert_eq!(
            pick_backend(ff, Path::new("x.flv"), Some((1920, 1080)), Some(720), 60.0),
            HwBackend::None
        );
        assert!(!cuda_driver_present());
        assert!(!backend_can_decode(
            ff,
            Path::new("x.flv"),
            HwBackend::Cuda,
            Some((1920, 1080)),
            Some(720),
            60.0
        ));
        assert!(!backend_can_decode(
            ff,
            Path::new("x.flv"),
            HwBackend::D3d11,
            Some((1920, 1080)),
            Some(720),
            60.0
        ));
    }

    /// 真实链路：按选中的后端解 30 帧 720p，输出字节数必须精确等于 frame_bytes × 帧数。
    /// 读帧线程是按 frame_bytes 做 read_exact 的，尺寸或像素格式差一点就会错位。
    #[test]
    #[ignore = "真实解码：需要 RS_TEST_FFMPEG（素材可自动生成）"]
    fn hw_chain_produces_exact_frames() {
        let ff = ffmpeg_path_required();
        let src = clip_or_make(&ff, "RS_TEST_CLIP_A", "fixture_chain.flv", 6, 1920, 1080, 0);
        let (sw, sh) = probe_size(&ff, &src).unwrap();
        let backend = pick_backend(&ff, &src, Some((sw, sh)), Some(720), 60.0);
        let (pre, vf, w, h) = build_chain(Some((sw, sh)), Some(720), 60.0, backend);
        eprintln!("后端={backend:?} 解码前参数={pre:?} 滤镜={vf}");
        let out = std::env::temp_dir().join("rs_test_chain.rgba");
        let _ = std::fs::remove_file(&out);
        let mut cmd = Command::new(&ff);
        cmd.args(["-hide_banner", "-loglevel", "error"])
            .args(&pre)
            .arg("-i")
            .arg(&src)
            .args([
                "-an",
                "-sn",
                "-vf",
                &vf,
                "-frames:v",
                "30",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
            ])
            .arg(&out);
        let st = cmd.status().unwrap();
        assert!(st.success(), "{backend:?} 链路直接失败");
        let len = std::fs::metadata(&out).unwrap().len() as usize;
        assert_eq!(len, w * h * 4 * 30, "{backend:?} 输出字节数不对（{w}x{h}）");
        let _ = std::fs::remove_file(&out);
    }

    /// 落后秒数必须跟码率走，不能是固定字节数：
    /// 同样是 4MB，在 1.4Mbps 的流上是 24 秒，在 8Mbps 的 4K 上只有 4 秒。
    #[test]
    fn lag_is_measured_in_seconds_not_bytes() {
        // 1.4Mbps ≈ 175KB/s：2 秒 = 350KB
        let two_sec = lag_seconds(1_000_000 + 350_000, 1_000_000, 175_000.0);
        assert!(
            (two_sec - 2.0).abs() < 0.01,
            "1.4Mbps 下 350KB 应折合 2 秒，实际 {two_sec}"
        );

        // 同样 4MB，在 1MB/s 的 4K 流上只有 4 秒（旧逻辑固定 4MB 判定会直接续播）
        let four_mb = lag_seconds(1_000_000 + 4_000_000, 1_000_000, 1_000_000.0);
        assert!(
            (four_mb - 4.0).abs() < 0.01,
            "4K 下 4MB 应折合 4 秒，实际 {four_mb}"
        );

        // 没估出码率时走兜底，不能除以 0 得 inf
        assert!(lag_seconds(1_400_000, 1_000_000, 0.0).is_finite());

        // 文件没长（甚至变小）时是 0，不是负数
        assert_eq!(lag_seconds(900, 1_000, 200_000.0), 0.0);
    }

    /// 播放窗口的布局要能在任意尺寸下画出来不 panic。
    /// 画面吃满整个窗口，控制条是底部浮层：矮窗口（900×200）走精简版分支，高窗口走完整版。
    /// 这里顺便喂一份真实弹幕 XML，确保画弹幕那条分支也被真正执行到。
    #[test]
    fn player_ui_renders_without_panic() {
        let dir = std::env::temp_dir().join(format!("rs_player_ui_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("x.flv");
        std::fs::write(&video, b"x").unwrap();
        std::fs::write(
            dir.join("x.xml"),
            "<i>\n  <d p=\"11.5,1,25,16777215,0,0,u,0\" user=\"a\">滚动弹幕</d>\n  <d p=\"11.8,5,25,16711680,0,0,u,0\" user=\"b\">顶部弹幕</d>\n  <d p=\"11.9,4,25,65280,0,0,u,0\" user=\"c\">底部弹幕</d>\n</i>\n",
        )
        .unwrap();

        let (tx, rx) = sync_channel(1);
        let mut p = Player {
            title: "布局".to_string(),
            state: State::Waiting,
            error: None,
            played: 12.0,
            files: vec![video],
            idx: 0,
            proc: None,
            rust: None,
            #[cfg(windows)]
            gpu: None,
            #[cfg(windows)]
            gview: None,
            rx,
            tx,
            tex: None,
            dir: dir.clone(),
            ids: vec!["1".to_string()],
            ffmpeg: PathBuf::from("ffmpeg.exe"),
            last_scan: Instant::now(),
            frames: 0,
            pending: None,
            eof_at_size: 0,
            bytes_per_sec: 0.0,
            last_lag_check: Instant::now(),
            audio: None,
            volume: 1.0,
            quality: Quality::Source,
            hw_decode: None,
            follow_live: false,
            dur: 60.0,
            dur_ref_size: 0,
            dur_tick: Instant::now(),
            dur_live: false,
            dur_calibrated: false,
            fps: DEFAULT_FPS,
            keep_aspect: true,
            tail_once: false,
            frame_w: 1080,
            frame_h: 1920,
            dm: crate::dm_overlay::DmTrack::new(),
            show_danmaku: true,
            dm_alpha: 0.50,
            show_dm_list: false,
        };
        let ctx = egui::Context::default();
        // 换片时 sync 会立刻读一次，这一步就是让弹幕真正进内存
        p.tick(&ctx);
        assert_eq!(p.dm.len(), 3, "弹幕没读进来，绘制分支其实没跑到");
        for size in [(700.0, 480.0), (240.0, 700.0), (900.0, 200.0)] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(size.0, size.1),
                )),
                ..Default::default()
            };
            // 跑两帧，第二帧才是稳定布局
            let _ = ctx.run(input.clone(), |ctx| {
                p.ui(ctx, 0.70);
            });
            let _ = ctx.run(input, |ctx| {
                p.ui(ctx, 0.70);
            });
        }

        // D 键要能翻开关：底栏那个「弹幕」勾选框读的就是这个字段
        let before = p.show_danmaku;
        {
            let c = egui::Context::default();
            // 事件必须挂在 RawInput 上：run() 会用新的 RawInput 覆盖 InputState，
            // 直接往 input_mut 里 push 会在这一帧被冲掉
            let mut ri = egui::RawInput::default();
            ri.events.push(egui::Event::Key {
                key: egui::Key::D,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            });
            let _ = c.run(ri, |c| {
                p.handle_keys(c);
            });
        }
        assert_ne!(p.show_danmaku, before, "D 键没切到弹幕开关");
    }

    /// 这些测试都要真实 ffmpeg。缺了就直接失败：它们本来就是 `#[ignore]` 手动跑的，
    /// 静默 return 只会让 cargo 记一个「什么都没验的 ok」。
    fn ffmpeg_path_required() -> PathBuf {
        std::env::var("RS_TEST_FFMPEG")
            .map(PathBuf::from)
            .ok()
            .filter(|p| p.is_file())
            .unwrap_or_else(|| {
                panic!("请设置 RS_TEST_FFMPEG 指向 ffmpeg.exe（这些是真实解码测试）")
            })
    }

    fn ffprobe_bin(ff: &Path) -> PathBuf {
        let name = if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        };
        ff.with_file_name(name)
    }

    /// 读视频流真实宽高。断言要靠它推导，不能再写死 1080×1920 这类常量。
    fn probe_size(ff: &Path, p: &Path) -> Option<(usize, usize)> {
        let out = Command::new(ffprobe_bin(ff))
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height",
                "-of",
                "csv=p=0",
            ])
            .arg(p)
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout);
        let mut it = s.trim().split(',');
        let w = it.next()?.trim().parse().ok()?;
        let h = it.next()?.trim().parse().ok()?;
        Some((w, h))
    }

    /// 读不到帧率就按 30 算：帧数阈值用它按「素材时长 × 帧率」推导，不再写死 240 这种数
    #[allow(dead_code)] // 帧率探测留给按素材算阈值的地方，当前测试没用到
    fn probe_fps(ff: &Path, p: &Path) -> f64 {
        let out = Command::new(ffprobe_bin(ff))
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=r_frame_rate",
                "-of",
                "csv=p=0",
            ])
            .arg(p)
            .output();
        let s = out
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let mut parts = s.split('/');
        let num: f64 = parts.next().unwrap_or("").parse().unwrap_or(0.0);
        let den: f64 = parts.next().and_then(|d| d.parse().ok()).unwrap_or(1.0);
        if num > 0.0 && den > 0.0 && num / den > 1.0 {
            num / den
        } else {
            30.0
        }
    }

    /// 竖屏素材：优先 `RS_TEST_CLIP_A` 指向的真实录播，没设置就现场造 1080×1920。
    fn clip_vertical(ff: &Path) -> PathBuf {
        clip_or_make(
            ff,
            "RS_TEST_CLIP_A",
            "fixture_vertical.flv",
            30,
            1080,
            1920,
            0,
        )
    }

    /// PK 横屏素材：优先 `RS_TEST_CLIP_B`，没设置就现场造 1600×1280。
    fn clip_pk(ff: &Path) -> PathBuf {
        clip_or_make(ff, "RS_TEST_CLIP_B", "fixture_pk.flv", 30, 1600, 1280, 120)
    }

    /// 「有真素材就用真素材，没有就造一份同规格的」。
    /// 造出来的是 testsrc2 画面 + 正弦音，规格由参数决定，所以任何只装了 ffmpeg
    /// 的机器都能跑，不需要人肉准备录像。生成物缓存在 %TEMP%/rs_test_fixtures，
    /// 规格对得上就复用，省掉每次重编码。
    fn clip_or_make(
        ff: &Path,
        env: &str,
        name: &str,
        secs: u32,
        w: u32,
        h: u32,
        hue: u32,
    ) -> PathBuf {
        if let Some(p) = std::env::var(env)
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.is_file())
        {
            return p;
        }
        let dir = std::env::temp_dir().join("rs_test_fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join(name);
        let reusable = out.is_file()
            && probe_size(ff, &out) == Some((w as usize, h as usize))
            && probe_duration(ff, &out)
                .map(|d| d >= secs as f64 - 1.0)
                .unwrap_or(false);
        if !reusable {
            make_clip_sized(ff, &out, secs, w, h, hue);
        }
        out
    }

    /// 播放中换画质档：尺寸要真的变，但位置要接着刚才，不能回到 0 秒
    #[test]
    #[ignore = "真实解码：需要 RS_TEST_FFMPEG（素材可自动生成）"]
    fn quality_switch_keeps_position() {
        let ff = ffmpeg_path_required();
        // 源尺寸只在生成素材时写一次，断言从它推导（360p 的宽 = 源宽 × 360 / 源高）
        let (w, h) = (1080u32, 1920u32);
        let (exp_w, exp_h) = (w as usize * 360 / h as usize, 360usize);
        let root = std::env::temp_dir().join("rs_player_quality_test");
        let _ = std::fs::remove_dir_all(&root);
        let room_dir = root.join("测试主播-1743783069");
        std::fs::create_dir_all(&room_dir).unwrap();
        let a = room_dir.join("测试主播_261205-030000_q.flv");
        make_clip_sized(&ff, &a, 8, w, h, 0);

        let mut p = Player::start_with(
            ff,
            root.clone(),
            vec!["1743783069".to_string()],
            "画质".to_string(),
            Some(a),
            Quality::Source,
        );
        assert_eq!(p.state, State::Playing, "起播失败：{:?}", p.error);
        assert_eq!(
            (p.frame_w, p.frame_h),
            (w as usize, h as usize),
            "原始分辨率档尺寸不对"
        );

        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(10) && p.played < 2.0 {
            if !p.pump() {
                std::thread::sleep(Duration::from_millis(5));
            }
            p.poll_state();
        }
        let before = p.played;
        assert!(before >= 1.5, "没播到 2 秒：{before}");

        p.quality = Quality::P360;
        p.spawn(before);
        println!(
            "换档前 {before:.2}s {w}x{h} → 换档后 {:.2}s {}x{}",
            p.played, p.frame_w, p.frame_h
        );

        assert_eq!(
            (p.frame_w, p.frame_h),
            (exp_w, exp_h),
            "360p 应按源比例出 {exp_w}×{exp_h}"
        );
        assert!(
            (p.played - before).abs() < 0.05,
            "换档后位置跳了：{before:.2} → {:.2}",
            p.played
        );

        // 换档后还能继续出帧
        let t = Instant::now();
        let mut got = 0;
        while t.elapsed() < Duration::from_secs(6) && got < 5 {
            if p.pump() {
                got += 1;
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
            p.poll_state();
        }
        assert!(got >= 5, "换档后没有画面：{got}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 起播位置：正在录制的文件应该跳到尾部跟播，而不是第 0 秒
    #[test]
    #[ignore = "真实解码：需要 RS_TEST_FFMPEG（素材可自动生成）"]
    fn live_start_points_near_tail() {
        let ff = ffmpeg_path_required();
        let a_src = clip_vertical(&ff);
        let tmp = std::env::temp_dir().join("rs_live_tail_probe.flv");
        let _ = std::fs::remove_file(&tmp);
        // 拷一份，mtime 就是现在 → 被当成正在录制的文件
        std::fs::copy(&a_src, &tmp).unwrap();

        let dur = probe_duration(&ff, &tmp).expect("ffprobe 应能读出时长");
        assert!(dur > 5.0, "素材太短，说明不了「跳到尾部」：{dur:.1}s");
        // fs::copy 会连 mtime 一起复制，这里直接按"正在写入"传参
        let (off, tail) = live_start_if(&ff, &tmp, true);
        let (off_old, tail_old) = live_start_if(&ff, &tmp, false);
        println!("时长={dur:.1}s 起播位置={off:?} 退回-sseof={tail}");

        assert!(!tail, "有时长时不该退回 -sseof");
        assert_eq!((off_old, tail_old), (None, false), "历史文件必须从头播");
        let off = off.expect("在写的文件应跳到尾部");
        // 只看相对关系：起播点必须落在后半段、且贴着尾部 2 秒内。
        // 不再写 `off > 60.0` —— 那等于要求素材必须长于 62 秒，是把素材规格写进了断言。
        assert!(
            off > dur * 0.5,
            "不该从第 0 秒附近开始，实测 {off:.1} / 总长 {dur:.1}"
        );
        assert!(
            (off - (dur - 2.0)).abs() < 1.5,
            "起播 {off:.1} 应接近 {:.1}",
            dur - 2.0
        );
        let _ = std::fs::remove_file(&tmp);
    }

    /// 进度条拖动 + 回到最新：拖动要能跳位置，回到最新要切到最后一个切片并贴到尾部
    #[test]
    #[ignore = "真实解码：需要 RS_TEST_FFMPEG（素材可自动生成）"]
    fn seek_and_jump_to_live() {
        let ff = ffmpeg_path_required();
        let (a_src, b_src) = (clip_vertical(&ff), clip_pk(&ff));
        let root = std::env::temp_dir().join("rs_player_seek_test");
        let _ = std::fs::remove_dir_all(&root);
        let room_dir = root.join("鱼吃鲨鲨-1743783069");
        std::fs::create_dir_all(&room_dir).unwrap();
        let a = room_dir.join("鱼吃鲨鲨_261204-222653_我有大事要宣布.flv");
        let b = room_dir.join("鱼吃鲨鲨_261204-223839_我有大事要宣布.flv");
        cut_copy(&ff, &a_src, &a, 12);
        std::thread::sleep(Duration::from_millis(1100));
        cut_copy(&ff, &b_src, &b, 12);

        let mut p = Player::start_with(
            ff,
            root.clone(),
            vec!["1743783069".to_string()],
            "拖动".to_string(),
            Some(a),
            Quality::P720,
        );
        assert_eq!(p.state, State::Playing, "起播失败：{:?}", p.error);
        println!(
            "第 1 个切片时长={:.1}s 尺寸={}x{}",
            p.dur, p.frame_w, p.frame_h
        );

        // 播 2 秒后拖到 8 秒
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(8) && p.played < 2.0 {
            if !p.pump() {
                std::thread::sleep(Duration::from_millis(5));
            }
            p.poll_state();
        }
        p.seek(8.0);
        assert!(
            (p.played - 8.0).abs() < 0.05,
            "拖动后位置应为 8 秒，实测 {:.2}",
            p.played
        );

        let t1 = Instant::now();
        let mut got = 0;
        while t1.elapsed() < Duration::from_secs(8) && got < 5 {
            if p.pump() {
                got += 1;
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
            p.poll_state();
        }
        assert!(got >= 5, "拖动后没有画面：{got}");

        // 回到最新：应该切到第二个切片并贴到尾部
        p.jump_to_live();
        println!(
            "回到最新后：第 {}/{} 个文件 位置={:.2}s 时长={:.1}s 尺寸={}x{}",
            p.idx + 1,
            p.files.len(),
            p.played,
            p.dur,
            p.frame_w,
            p.frame_h
        );
        assert_eq!(p.idx, 1, "应该切到最后一个切片");
        assert!(
            p.played > p.dur - 4.0,
            "应贴到尾部，位置 {:.2} 总长 {:.1}",
            p.played,
            p.dur
        );

        let t2 = Instant::now();
        let mut got2 = 0;
        while t2.elapsed() < Duration::from_secs(8) && got2 < 5 {
            if p.pump() {
                got2 += 1;
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
            p.poll_state();
        }
        assert!(got2 >= 5, "回到最新后没有画面：{got2}");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn make_clip(ff: &Path, out: &Path, secs: u32, hue: u32) {
        make_clip_sized(ff, out, secs, 720, 1280, hue);
    }

    /// 造一段测试素材：testsrc2 画面 + 440Hz 正弦音。
    /// 带音轨是因为音频那条测试要拿它解出非静音样本。
    fn make_clip_sized(ff: &Path, out: &Path, secs: u32, w: u32, h: u32, hue: u32) {
        let _ = std::fs::remove_file(out);
        let st = Command::new(ff)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size={w}x{h}:rate=30:duration={secs}"))
            .args(["-f", "lavfi", "-i"])
            .arg(format!("sine=frequency=440:duration={secs}"))
            .args(["-vf", &format!("hue=h={hue}")])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "60",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-shortest",
                "-y",
            ])
            .arg(out)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        assert!(
            st.map(|s| s.success()).unwrap_or(false),
            "生成测试片段失败：{}",
            out.display()
        );
    }

    /// 画布中间一行非黑像素的宽度，用来判断画面是补边还是铺满
    fn span_mid_row(buf: &[u8], w: usize, h: usize) -> (usize, usize) {
        let y = h / 2;
        let mut left = None;
        let mut right = 0usize;
        for x in 0..w {
            let i = (y * w + x) * 4;
            if buf[i] > 20 || buf[i + 1] > 20 || buf[i + 2] > 20 {
                if left.is_none() {
                    left = Some(x);
                }
                right = x;
            }
        }
        (left.unwrap_or(0), right)
    }

    /// 把一帧等比缩放并居中贴到 640×360 黑底上，只给演示编码用
    fn pad_to_640(buf: &[u8], sw: usize, sh: usize) -> Vec<u8> {
        let (dw, dh) = (640usize, 360usize);
        let mut out = vec![0u8; dw * dh * 4];
        if sw == 0 || sh == 0 || buf.len() < sw * sh * 4 {
            return out;
        }
        let s = (dw as f32 / sw as f32).min(dh as f32 / sh as f32);
        let tw = ((sw as f32 * s) as usize).max(1);
        let th = ((sh as f32 * s) as usize).max(1);
        let (ox, oy) = ((dw - tw) / 2, (dh - th) / 2);
        for y in 0..th {
            let srow = (y * sh / th).min(sh - 1);
            for x in 0..tw {
                let sx = (x * sw / tw).min(sw - 1);
                let si = (srow * sw + sx) * 4;
                let di = ((y + oy) * dw + x + ox) * 4;
                out[di..di + 4].copy_from_slice(&buf[si..si + 4]);
            }
        }
        out
    }

    /// 两个切片连续播放，统计切文件那一刻的帧间隔。
    /// 长度按 4 秒一段，比真实的 39 分钟更容易暴露切换问题。
    #[test]
    #[ignore = "真实解码：需要 RS_TEST_FFMPEG"]
    fn switching_clips_keeps_frames_flowing() {
        let ff = ffmpeg_path_required();
        let root = std::env::temp_dir().join("rs_player_switch_test");
        let _ = std::fs::remove_dir_all(&root);
        let room_dir = root.join("测试主播-1743783069");
        std::fs::create_dir_all(&room_dir).unwrap();

        let a = room_dir.join("测试主播_261205-010000_a.flv");
        let b = room_dir.join("测试主播_261205-010030_b.flv");
        make_clip(&ff, &a, 4, 0);
        std::thread::sleep(Duration::from_millis(1100)); // 让 mtime 明确分先后
        make_clip(&ff, &b, 4, 120);

        let mut p = Player::start(
            ff,
            root.clone(),
            vec!["1743783069".to_string()],
            "测试".to_string(),
            Some(a),
        );
        assert_eq!(p.files.len(), 2, "应该扫到两个切片");
        assert_eq!(p.state, State::Playing, "起播失败：{:?}", p.error);

        let began = Instant::now();
        let mut last = began;
        let mut max_gap = Duration::ZERO;
        let mut frames = 0u32;
        let mut switch_gap = Duration::ZERO;

        while began.elapsed() < Duration::from_secs(16) {
            p.poll_state();
            if p.pump() {
                let now = Instant::now();
                let gap = now.duration_since(last);
                if frames > 0 {
                    if gap > max_gap {
                        max_gap = gap;
                    }
                    if p.idx == 1 && switch_gap.is_zero() {
                        switch_gap = gap;
                    }
                }
                last = now;
                frames += 1;
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
            if p.state == State::Waiting && last.elapsed() > Duration::from_millis(1500) {
                break;
            }
        }

        println!(
            "帧数={frames} 最大间隔={:?} 切到第2个文件的首帧间隔={:?} 结束状态={:?}",
            max_gap, switch_gap, p.state
        );
        // 阈值按「素材时长 × 帧率」推导（每段 4 秒、30fps，两段共 240 帧），
        // 只要求拿到 40%，避免低配机偶发红；不再写死 100/240 这种凭印象的数字。
        let expect = 8.0 * 30.0;
        println!(
            "期望帧数≈{expect:.0}（2×4 秒 × 30fps），要求 ≥{:.0}",
            expect * 0.4
        );

        assert!(p.idx == 1, "没有自动切到第二个切片，停在 idx={}", p.idx);
        assert!(
            frames as f64 >= expect * 0.4,
            "帧数太少：{frames}（期望≈{expect:.0}）"
        );
        assert!(
            max_gap < Duration::from_millis(1200),
            "切换处出现长空档：{max_gap:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// PK 分屏：前后两个切片分辨率不同（竖屏单人 → 横屏双人）。
    /// 现在画布跟着源比例走：竖屏就该是竖的、PK 就该是横的，任何一段都不许补黑边压成 16:9。
    #[test]
    #[ignore = "真实解码：需要 RS_TEST_FFMPEG"]
    fn pk_switch_resolution_keeps_canvas() {
        let ff = ffmpeg_path_required();
        // 期望尺寸只定义一次，生成素材和断言都用它，避免"素材改了断言没改"
        let (wa, ha) = (720u32, 1280u32);
        let (wb, hb) = (1920u32, 1080u32);
        let root = std::env::temp_dir().join("rs_player_pk_test");
        let _ = std::fs::remove_dir_all(&root);
        let room_dir = root.join("测试主播-1743783069");
        std::fs::create_dir_all(&room_dir).unwrap();

        let a = room_dir.join("测试主播_261205-020000_a.flv");
        let b = room_dir.join("测试主播_261205-020030_b.flv");
        make_clip_sized(&ff, &a, 4, wa, ha, 0); // 单人竖屏
        std::thread::sleep(Duration::from_millis(1100));
        make_clip_sized(&ff, &b, 4, wb, hb, 120); // PK 双人横屏

        let mut p = Player::start_with(
            ff,
            root.clone(),
            vec!["1743783069".to_string()],
            "PK测试".to_string(),
            Some(a),
            Quality::Source,
        );
        assert_eq!(p.files.len(), 2, "应该扫到两个切片");
        assert_eq!(p.state, State::Playing, "起播失败：{:?}", p.error);

        let began = Instant::now();
        let mut last = began;
        let mut max_gap = Duration::ZERO;
        let mut frames = 0u32;
        let mut span_a = 0usize;
        let mut span_b = 0usize;
        let mut size_a = (0usize, 0usize);
        let mut size_b = (0usize, 0usize);
        let mut bad_len = 0u32;

        while began.elapsed() < Duration::from_secs(18) {
            p.poll_state();
            if p.pump() {
                let now = Instant::now();
                let gap = now.duration_since(last);
                if frames > 0 && gap > max_gap {
                    max_gap = gap;
                }
                last = now;
                frames += 1;
                let idx = p.idx;
                let (fw, fh) = (p.frame_w, p.frame_h);
                if let Some(buf) = p.pending.take() {
                    if buf.len() != fw * fh * 4 {
                        bad_len += 1;
                    }
                    if p.played > 1.0 {
                        let (l, r) = span_mid_row(&buf, fw, fh);
                        if idx == 0 && span_a == 0 {
                            span_a = r.saturating_sub(l);
                            size_a = (fw, fh);
                        }
                        if idx == 1 && span_b == 0 {
                            span_b = r.saturating_sub(l);
                            size_b = (fw, fh);
                        }
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
            if p.state == State::Waiting && last.elapsed() > Duration::from_millis(1500) {
                break;
            }
        }

        println!(
            "帧数={frames} 最大间隔={:?} 竖屏 {}x{} 内容宽={span_a} / PK {}x{} 内容宽={span_b} 异常帧={bad_len} 结束={:?}",
            max_gap, size_a.0, size_a.1, size_b.0, size_b.1, p.state
        );

        assert_eq!(bad_len, 0, "出现长度和当前尺寸不匹配的帧");
        assert_eq!(p.idx, 1, "没有切到 PK 之后的切片");
        assert!(
            max_gap < Duration::from_millis(1200),
            "切换处空档过大：{max_gap:?}"
        );
        // 画布必须等于「素材本身」的宽高（这里就是生成时用的那组尺寸）
        assert_eq!(
            size_a,
            (wa as usize, ha as usize),
            "竖屏段画布应与源一致，实测 {size_a:?}"
        );
        assert_eq!(
            size_b,
            (wb as usize, hb as usize),
            "PK 段画布应与源一致，实测 {size_b:?}"
        );
        // 内容宽度不再是"是否铺满 16:9"的判据，只确认不是整行黑的
        assert!(
            span_a as f32 > wa as f32 * 0.5,
            "竖屏内容宽异常，实测 {span_a}"
        );
        assert!(
            span_b as f32 > wb as f32 * 0.5,
            "PK 内容宽异常，实测 {span_b}"
        );
        let expect = 8.0 * 30.0;
        assert!(
            frames as f64 >= expect * 0.4,
            "帧数太少：{frames}（期望≈{expect:.0}）"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 把 src 开头 n 字节写成 dst，模拟录播姬已经写了一小段
    fn write_head(src: &Path, dst: &Path, n: u64) {
        use std::io::{Read, Write};
        let mut s = std::fs::File::open(src).unwrap();
        let mut d = std::fs::File::create(dst).unwrap();
        let mut buf = vec![0u8; n as usize];
        s.read_exact(&mut buf).unwrap();
        d.write_all(&buf).unwrap();
        d.sync_all().unwrap();
    }

    /// 按固定速率往 dst 尾部追加 src 从 start 开始的内容（模拟录制写入）
    fn feed_from(src: &Path, dst: &Path, start: u64, rate: u64) {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut s = std::fs::File::open(src).unwrap();
        s.seek(SeekFrom::Start(start)).unwrap();
        let mut d = std::fs::OpenOptions::new().append(true).open(dst).unwrap();
        let mut buf = vec![0u8; 8192];
        let t0 = Instant::now();
        let mut written = 0u64;
        loop {
            let n = match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            if d.write_all(&buf[..n]).is_err() {
                break;
            }
            let _ = d.flush();
            written += n as u64;
            let target = Duration::from_secs_f64(written as f64 / rate as f64);
            let el = t0.elapsed();
            if target > el {
                std::thread::sleep(target - el);
            }
        }
    }

    /// 从真实录制文件里切一段，保持原分辨率/码率/GOP（-c copy，不重编码）
    fn cut_copy(ff: &Path, src: &Path, out: &Path, secs: u32) {
        let _ = std::fs::remove_file(out);
        let st = Command::new(ff)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-t",
                &secs.to_string(),
            ])
            .arg("-i")
            .arg(src)
            .args(["-c", "copy", "-y"])
            .arg(out)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        assert!(
            st.map(|s| s.success()).unwrap_or(false),
            "截取真实片段失败：{}",
            src.display()
        );
    }

    /// 用录播文件走一遍真实解码路径的 PK 切换：竖屏 → PK 横屏。
    /// 素材优先 `RS_TEST_CLIP_A/B`，没设置就现场生成同规格的（1080×1920 / 1600×1280）。
    #[test]
    #[ignore = "真实解码：需要 RS_TEST_FFMPEG（素材可自动生成）"]
    fn real_clips_vertical_to_pk() {
        let ff = ffmpeg_path_required();
        let (a_src, b_src) = (clip_vertical(&ff), clip_pk(&ff));
        // 期望尺寸从素材读，不再写死 1080×1920 / 1600×1280
        let (wa, ha) = probe_size(&ff, &a_src).expect("读不出 A 段的分辨率");
        let (wb, hb) = probe_size(&ff, &b_src).expect("读不出 B 段的分辨率");
        println!("素材 A={wa}×{ha}  B={wb}×{hb}");

        let root = std::env::temp_dir().join("rs_player_real_test");
        let _ = std::fs::remove_dir_all(&root);
        let room_dir = root.join("鱼吃鲨鲨-1743783069");
        std::fs::create_dir_all(&room_dir).unwrap();

        // 各取 12 秒，分辨率不动
        let a = room_dir.join("鱼吃鲨鲨_261204-222653_我有大事要宣布.flv");
        let b = room_dir.join("鱼吃鲨鲨_261204-223839_我有大事要宣布.flv");
        cut_copy(&ff, &a_src, &a, 12);
        std::thread::sleep(Duration::from_millis(1100));
        cut_copy(&ff, &b_src, &b, 12);

        let mut p = Player::start(
            ff,
            root.clone(),
            vec!["1743783069".to_string()],
            "真实切换".to_string(),
            Some(a),
        );
        assert_eq!(p.files.len(), 2, "应该扫到两个真实切片");
        assert_eq!(p.state, State::Playing, "起播失败：{:?}", p.error);

        let began = Instant::now();
        let mut last = began;
        let mut max_gap = Duration::ZERO;
        let mut gap_at_switch = Duration::ZERO;
        let mut frames = 0u32;
        let mut span_a = 0usize;
        let mut span_b = 0usize;
        let mut size_a = (0usize, 0usize);
        let mut size_b = (0usize, 0usize);
        let mut bad_len = 0u32;

        while began.elapsed() < Duration::from_secs(40) {
            p.poll_state();
            if p.pump() {
                let now = Instant::now();
                let gap = now.duration_since(last);
                if frames > 0 {
                    if gap > max_gap {
                        max_gap = gap;
                    }
                    if p.idx == 1 && gap_at_switch.is_zero() {
                        gap_at_switch = gap;
                    }
                }
                last = now;
                frames += 1;
                let idx = p.idx;
                let (fw, fh) = (p.frame_w, p.frame_h);
                if let Some(buf) = p.pending.take() {
                    if buf.len() != fw * fh * 4 {
                        bad_len += 1;
                    }
                    if p.played > 2.0 {
                        let (l, r) = span_mid_row(&buf, fw, fh);
                        if idx == 0 && span_a == 0 {
                            span_a = r.saturating_sub(l);
                            size_a = (fw, fh);
                        }
                        if idx == 1 && span_b == 0 {
                            span_b = r.saturating_sub(l);
                            size_b = (fw, fh);
                        }
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
            if p.state == State::Waiting && last.elapsed() > Duration::from_millis(1500) {
                break;
            }
        }

        println!(
            "帧数={frames} 最大间隔={:?} 切换处首帧间隔={:?} 首段 {:?} 内容宽={span_a} / 次段 {:?} 内容宽={span_b} 异常帧={bad_len} 结束={:?}",
            max_gap, gap_at_switch, size_a, size_b, p.state
        );

        assert_eq!(bad_len, 0, "出现长度和当前尺寸不匹配的帧");
        assert_eq!(p.idx, 1, "没有切到第二个切片");
        assert!(
            max_gap < Duration::from_millis(1200),
            "切换处空档过大：{max_gap:?}"
        );
        // 画布必须等于各段素材自己的宽高
        assert_eq!(
            size_a,
            (wa, ha),
            "首段画布应与源 {wa}×{ha} 一致，实测 {size_a:?}"
        );
        assert_eq!(
            size_b,
            (wb, hb),
            "次段画布应与源 {wb}×{hb} 一致，实测 {size_b:?}"
        );
        // 内容宽度按「自己宽度的比例」判，不再比较两段谁更宽（那是素材属性，不是播放器行为）
        assert!(
            span_a as f32 > wa as f32 * 0.4,
            "首段几乎全是黑的：{span_a}"
        );
        assert!(
            span_b as f32 > wb as f32 * 0.4,
            "次段几乎全是黑的：{span_b}"
        );
        let expect = 24.0 * 30.0;
        assert!(
            frames as f64 >= expect * 0.4,
            "帧数太少：{frames}（期望≈{expect:.0}）"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 模拟录播姬边录边写：按素材真实码率把片段往文件尾部追加，
    /// 播放器同时跟着播，随后切片换成 PK 那段。
    /// 验证：追上写入进度不会崩、攒够数据能续播、切片到来能接上。
    #[test]
    #[ignore = "真实解码：需要 RS_TEST_FFMPEG（素材可自动生成）"]
    fn real_clips_live_growth_and_pk_switch() {
        let ff = ffmpeg_path_required();
        let (a_src, b_src) = (clip_vertical(&ff), clip_pk(&ff));
        // 喂数据的速度按素材真实码率算：原来写死 500 KB/s 是某一份素材的码率，
        // 换成别的分辨率/编码就跟真实录制对不上了
        let feed_rate = |p: &Path| -> u64 {
            let len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(4_000_000);
            let d = probe_duration(&ff, p).unwrap_or(12.0).max(1.0);
            ((len as f64 / d) as u64).max(50_000)
        };
        let (rate_a, rate_b) = (feed_rate(&a_src), feed_rate(&b_src));
        println!("喂数据速率 A={rate_a} B={rate_b} 字节/秒");

        let src_root = std::env::temp_dir().join("rs_player_live_src");
        let _ = std::fs::remove_dir_all(&src_root);
        std::fs::create_dir_all(&src_root).unwrap();
        let src_a = src_root.join("a.flv");
        let src_b = src_root.join("b.flv");
        cut_copy(&ff, &a_src, &src_a, 12);
        cut_copy(&ff, &b_src, &src_b, 12);

        let root = std::env::temp_dir().join("rs_player_live_test");
        let _ = std::fs::remove_dir_all(&root);
        let room_dir = root.join("鱼吃鲨鲨-1743783069");
        std::fs::create_dir_all(&room_dir).unwrap();
        let a = room_dir.join("鱼吃鲨鲨_261204-222653_我有大事要宣布.flv");
        let b = room_dir.join("鱼吃鲨鲨_261204-223839_我有大事要宣布.flv");

        // 录制已经写了一小段，播放器从这里起播
        let head = 1_000_000u64;
        write_head(&src_a, &a, head);
        let mut p = Player::start_with(
            ff,
            root.clone(),
            vec!["1743783069".to_string()],
            "边录边播".to_string(),
            Some(a.clone()),
            Quality::P720,
        );
        assert_eq!(p.state, State::Playing, "起播失败：{:?}", p.error);

        let (sa, sb, da, db) = (src_a.clone(), src_b.clone(), a.clone(), b.clone());
        let feeder = std::thread::spawn(move || {
            feed_from(&sa, &da, head, rate_a);
            write_head(&sb, &db, head);
            feed_from(&sb, &db, head, rate_b);
        });

        let began = Instant::now();
        let mut last = began;
        let mut max_gap = Duration::ZERO;
        let mut frames = 0u32;
        let mut bad_len = 0u32;
        let mut waits = 0u32;

        while began.elapsed() < Duration::from_secs(60) {
            p.poll_state();
            if p.pump() {
                let now = Instant::now();
                let gap = now.duration_since(last);
                if frames > 0 {
                    if gap > max_gap {
                        max_gap = gap;
                    }
                    if gap > Duration::from_millis(800) {
                        waits += 1;
                    }
                }
                last = now;
                frames += 1;
                let (fw, fh) = (p.frame_w, p.frame_h);
                if let Some(buf) = p.pending.take()
                    && buf.len() != fw * fh * 4
                {
                    bad_len += 1;
                }
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
            if p.state == State::Waiting && last.elapsed() > Duration::from_millis(12000) {
                break;
            }
        }
        let _ = feeder.join();

        println!(
            "帧数={frames} 最大间隔={:?} 超过800ms的停顿={waits}次 异常帧={bad_len} 切到文件={} 结束={:?}",
            max_gap,
            p.idx + 1,
            p.state
        );

        assert_eq!(bad_len, 0, "出现长度和当前尺寸不匹配的帧");
        assert_eq!(p.idx, 1, "没有切到 PK 之后的切片");
        // 24 秒素材 × 30fps ≈ 720 帧；边录边播会丢一部分，只要求 40%
        let expect = 24.0 * 30.0;
        assert!(
            frames as f64 >= expect * 0.4,
            "帧数太少：{frames}（期望≈{expect:.0}），边录边播丢内容过多"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&src_root);
    }

    /// 把 Player 真实渲染出来的帧录成 mp4，用来肉眼确认切换过程。
    /// `RS_TEST_DEMO_OUT` 指定输出路径；素材优先用 `RS_TEST_CLIP_A/B`，否则现场生成。
    #[test]
    #[ignore = "真实解码：需要 RS_TEST_FFMPEG（素材可自动生成），产物是给人看的 mp4"]
    fn record_switch_demo_video() {
        use std::io::Write;
        let ff = ffmpeg_path_required();
        let (a_src, b_src) = (clip_vertical(&ff), clip_pk(&ff));
        let out = PathBuf::from(
            std::env::var("RS_TEST_DEMO_OUT")
                .unwrap_or_else(|_| "E:\\AI-models\\_raw_rel13\\播放切换演示.mp4".to_string()),
        );
        if let Some(dir) = out.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::remove_file(&out);

        let root = std::env::temp_dir().join("rs_player_demo");
        let _ = std::fs::remove_dir_all(&root);
        let room_dir = root.join("鱼吃鲨鲨-1743783069");
        std::fs::create_dir_all(&room_dir).unwrap();
        let a = room_dir.join("鱼吃鲨鲨_261204-222653_我有大事要宣布.flv");
        let b = room_dir.join("鱼吃鲨鲨_261204-223839_我有大事要宣布.flv");
        cut_copy(&ff, &a_src, &a, 8);
        std::thread::sleep(Duration::from_millis(1100));
        cut_copy(&ff, &b_src, &b, 8);

        // 编码器直接吃播放器的帧
        let mut enc = Command::new(&ff)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                "640x360",
                "-r",
                "15",
                "-i",
                "-",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "20",
                "-pix_fmt",
                "yuv420p",
                "-y",
            ])
            .arg(&out)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动编码器失败");
        let mut sink = enc.stdin.take().unwrap();

        let mut p = Player::start_with(
            ff,
            root.clone(),
            vec!["1743783069".to_string()],
            "演示".to_string(),
            Some(a),
            Quality::P360,
        );
        assert_eq!(p.state, State::Playing, "起播失败：{:?}", p.error);

        let began = Instant::now();
        let mut written = 0u32;
        let mut last = began;
        let mut last_size = (p.frame_w, p.frame_h);
        while began.elapsed() < Duration::from_secs(30) {
            p.poll_state();
            let mut any = false;
            while let Ok(buf) = p.rx.try_recv() {
                // 切换瞬间 rx 里可能还有上一段的帧，尺寸按实际长度认
                let cur = (p.frame_w, p.frame_h);
                let size = if buf.len() == cur.0 * cur.1 * 4 {
                    cur
                } else {
                    last_size
                };
                if buf.len() != size.0 * size.1 * 4 {
                    continue;
                }
                last_size = size;
                // 演示片的编码器只吃固定 640×360，等比缩放进黑底
                let frame = if size == (640, 360) {
                    buf
                } else {
                    pad_to_640(&buf, size.0, size.1)
                };
                sink.write_all(&frame).unwrap();
                written += 1;
                any = true;
                let now = Instant::now();
                if written % 30 == 1 {
                    println!(
                        "t={:>5.2}s 第{}个文件 状态={:?}",
                        began.elapsed().as_secs_f32(),
                        p.idx + 1,
                        p.state
                    );
                }
                last = now;
            }
            if !any {
                std::thread::sleep(Duration::from_millis(3));
            }
            if p.state == State::Waiting && last.elapsed() > Duration::from_millis(1200) {
                break;
            }
        }
        drop(sink);
        let st = enc.wait().unwrap();
        println!(
            "写入帧数={written} 编码器退出={:?} 输出={}",
            st,
            out.display()
        );
        assert!(st.success(), "编码失败");
        // 2×8 秒、30fps ≈ 480 帧，只要求 40%
        assert!(
            written as f64 >= 16.0 * 30.0 * 0.4,
            "录制帧数太少：{written}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 底部固定弹幕（mode 4）必须让开控制条浮层，多条并存时要错开而不是叠在一起。
    ///
    /// 这就是「弹幕只显示『进来了』」「真聊天一条也看不见」那个 bug 的回归测试：
    /// 真聊天全是 mode 4，原来固定贴在 rect.bottom()-10，正好被浮层整块盖住。
    #[test]
    fn fixed_danmaku_avoids_bar_and_stacks() {
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 450.0));
        let (top, line_h) = (6.0, 20.0);

        // 浮层收起：贴底 10px
        let resting = fixed_danmaku_y(rect, 0.0, top, line_h, 4, 0);
        assert!(
            (resting - (rect.bottom() - 10.0)).abs() < 0.01,
            "贴底位置不对：{resting}"
        );

        // 浮层弹出 66px：整条上移同样的高度，不能还留在浮层底下
        let lifted = fixed_danmaku_y(rect, 66.0, top, line_h, 4, 0);
        assert!(
            (resting - lifted - 66.0).abs() < 0.01,
            "没有让开浮层：收起时 {resting}，弹出时 {lifted}"
        );

        // 第二条（更老的那条）往上顶一行，不能和最新那条重合
        let older = fixed_danmaku_y(rect, 66.0, top, line_h, 4, 1);
        assert!(
            older <= lifted - line_h * 0.9,
            "旧弹幕没上移：新 {lifted} / 旧 {older}"
        );

        // 挤太多条时兜在画面里，不许画到画外
        let many = fixed_danmaku_y(rect, 66.0, top, line_h, 4, 999);
        assert!(
            many >= rect.top() + line_h - 0.01,
            "堆过头跑到画面外：{many}"
        );

        // 顶部固定（mode 5）：第一行留给它，也是越老越往下
        let t0 = fixed_danmaku_y(rect, 66.0, top, line_h, 5, 0);
        assert!(t0 >= top + line_h - 0.01, "顶部固定弹幕压到第一行了：{t0}");
        let t1 = fixed_danmaku_y(rect, 66.0, top, line_h, 5, 1);
        assert!(t1 > t0, "顶部固定弹幕没有往下错开：{t0} / {t1}");
        // 顶部那批不受底部浮层影响
        assert!((t0 - fixed_danmaku_y(rect, 0.0, top, line_h, 5, 0)).abs() < 0.01);
    }

    /// 上面那条只验算式，这条验真画出来落在哪：鼠标压到底部把控制条调出来后，
    /// mode 4 的文字不能再落在浮层范围内。原来就是贴底画、被浮层整块盖住。
    #[test]
    fn bottom_danmaku_is_drawn_above_the_control_bar() {
        let dir = std::env::temp_dir().join(format!("rs_player_bar_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("x.flv");
        std::fs::write(&video, b"x").unwrap();
        // 两条 mode 4：验证可见性，顺带验证并存时会错开
        std::fs::write(
            dir.join("x.xml"),
            "<i>\n  <d p=\"11.2,4,25,16777215,0,0,u,0\" user=\"a\">底部弹幕甲</d>\n  <d p=\"11.9,4,25,16777215,0,0,u,0\" user=\"b\">底部弹幕乙</d>\n</i>\n",
        )
        .unwrap();

        let (tx, rx) = sync_channel(1);
        let mut p = Player {
            title: "浮层遮挡".to_string(),
            state: State::Waiting,
            error: None,
            played: 12.0,
            files: vec![video],
            idx: 0,
            proc: None,
            rust: None,
            #[cfg(windows)]
            gpu: None,
            #[cfg(windows)]
            gview: None,
            rx,
            tx,
            tex: None,
            dir: dir.clone(),
            ids: vec!["1".to_string()],
            ffmpeg: PathBuf::from("ffmpeg.exe"),
            last_scan: Instant::now(),
            frames: 0,
            pending: None,
            eof_at_size: 0,
            bytes_per_sec: 0.0,
            last_lag_check: Instant::now(),
            audio: None,
            volume: 1.0,
            quality: Quality::Source,
            hw_decode: None,
            follow_live: false,
            dur: 60.0,
            dur_ref_size: 0,
            dur_tick: Instant::now(),
            dur_live: false,
            dur_calibrated: false,
            fps: DEFAULT_FPS,
            keep_aspect: true,
            tail_once: false,
            frame_w: 1080,
            frame_h: 1920,
            dm: crate::dm_overlay::DmTrack::new(),
            show_danmaku: true,
            dm_alpha: 0.50,
            show_dm_list: false,
        };

        let ctx = egui::Context::default();
        p.tick(&ctx);
        assert_eq!(p.dm.len(), 2, "弹幕没读进来");

        // 700×480 走完整控制条（66），鼠标压在底部中心
        let size = egui::vec2(700.0, 480.0);
        let bar_h = 66.0;
        let mut ys: Vec<(String, f32)> = Vec::new();
        // 多跑几帧：浮层是 0.22 秒的动画，要等它涨到 1 才是「盖住弹幕」的真实状态
        for _ in 0..30 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events: vec![egui::Event::PointerMoved(egui::pos2(
                    size.x * 0.5,
                    size.y - 20.0,
                ))],
                ..Default::default()
            };
            let out = ctx.run(input, |ctx| {
                p.ui(ctx, 0.70);
            });
            ys.clear();
            collect_text_ys(&out.shapes, &mut ys);
        }

        let bottoms: Vec<f32> = ys
            .iter()
            .filter(|(t, _)| t.starts_with("底部弹幕"))
            .map(|(_, y)| *y)
            .collect();
        assert!(
            !bottoms.is_empty(),
            "底部弹幕一条都没画出来，绘制分支没跑到"
        );
        let limit = size.y - bar_h - 10.0 + 1.0;
        for y in &bottoms {
            assert!(
                *y <= limit,
                "底部弹幕仍落在控制条里：y={y} > {limit}（屏幕高 {}）",
                size.y
            );
        }
        // 两条并存时不能重合（重合就是原来的「糊成一坨」）
        let mut uniq = bottoms.clone();
        uniq.sort_by(f32::total_cmp);
        uniq.dedup_by(|a, b| (*a - *b).abs() < 1.0);
        assert!(uniq.len() >= 2, "两条底部弹幕叠在同一点：{bottoms:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 递归收出所有文字形状的（正文，基线 y），`Shape::Vec` 也要钻进去
    fn collect_text_ys(shapes: &[egui::epaint::ClippedShape], out: &mut Vec<(String, f32)>) {
        fn walk(s: &egui::Shape, out: &mut Vec<(String, f32)>) {
            match s {
                egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.pos.y)),
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        for cs in shapes {
            walk(&cs.shape, out);
        }
    }
}
