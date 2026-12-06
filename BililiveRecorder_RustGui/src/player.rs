//! 内嵌播放：ffmpeg 把画面解码成 rawvideo 走管道，这里读帧交给 egui 纹理显示。
//! 播放列表按文件时间顺序推进，录播姬切片（默认 39 分钟）后自动接下一个文件，
//! 窗口不重建，所以切片处看起来是连续的。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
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

const FPS: f64 = 15.0;
const SCAN_EVERY: Duration = Duration::from_secs(2);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 找同目录的 ffprobe
fn ffprobe_path(ffmpeg: &Path) -> Option<PathBuf> {
    if let Some(dir) = ffmpeg.parent() {
        for name in ["ffprobe.exe", "ffprobe"] {
            let c = dir.join(name);
            if c.is_file() { return Some(c); }
        }
    }
    // ffmpeg 从 PATH 找到时同目录里没有 ffprobe，再试一次 PATH
    let ok = Command::new("ffprobe").arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status();
    if ok.map(|s| s.success()).unwrap_or(false) { return Some(PathBuf::from("ffprobe")); }
    None
}

/// 用 ffprobe 取源分辨率，取不到就当作未知（退回 640×360 补边）
pub fn probe_size(ffmpeg: &Path, file: &Path) -> Option<(usize, usize)> {
    let probe = ffprobe_path(ffmpeg)?;
    let mut cmd = Command::new(probe);
    cmd.args(["-v", "error", "-select_streams", "v:0", "-show_entries",
        "stream=width,height", "-of", "csv=s=x:p=0"])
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
    cmd.args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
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
    text.trim().trim_end_matches(',').parse::<f64>().ok().filter(|d| d.is_finite() && *d > 0.0)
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

/// 起播位置：文件还在录就跳到末尾前 2 秒跟播，别让用户从这场直播的第 0 秒看起。
/// 返回 (跳到的秒数, 是否交给 -sseof)。拿不到时长时第二项为 true。
fn live_start(ffmpeg: &Path, file: &Path) -> (Option<f64>, bool) {
    live_start_if(ffmpeg, file, is_writing(file))
}

fn live_start_if(ffmpeg: &Path, file: &Path, writing: bool) -> (Option<f64>, bool) {
    if !writing { return (None, false); }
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

/// 找 ffmpeg：设置里填的 ffmpeg.exe / ffplay.exe / 目录 → 程序目录 → PATH
pub fn find_ffmpeg(exe_dir: &Path, player_path: &str) -> Option<PathBuf> {
    let p = player_path.trim_matches('"').trim();
    if !p.is_empty() {
        let path = Path::new(p);
        let mut dirs: Vec<&Path> = Vec::new();
        if path.is_dir() { dirs.push(path); }
        if let Some(dir) = path.parent() { dirs.push(dir); }
        for dir in dirs {
            for name in ["ffmpeg.exe", "ffmpeg"] {
                let c = dir.join(name);
                if c.is_file() { return Some(c); }
            }
        }
    }
    for name in ["ffmpeg.exe", "ffmpeg"] {
        let c = exe_dir.join(name);
        if c.is_file() { return Some(c); }
    }
    let probe = Command::new("ffmpeg").arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status();
    if probe.map(|s| s.success()).unwrap_or(false) { return Some(PathBuf::from("ffmpeg")); }
    None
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
    /// 声音通路；没有可用输出设备时为 None，播放继续但无声
    audio: Option<crate::audio::Audio>,
    /// 音量 0..=1，跟着 audio 同步
    pub volume: f32,
    /// 画质档
    pub quality: Quality,
    /// 起播时是否跳到正在录制文件的实时位置（只生效一次）
    follow_live: bool,
    /// 当前文件已录制总长（秒），进度条用；拿不到就是 0
    dur: f64,
    /// 画面是否按源比例显示；关掉就跟着窗口比例铺满（会拉伸）
    pub keep_aspect: bool,
    /// 下一次起播直接交给 -sseof（拿不到时长时用）
    tail_once: bool,
    /// 当前这一段解码输出的像素尺寸（随源比例变，不再固定 16:9）
    frame_w: usize,
    frame_h: usize,
}

impl Player {
    pub fn start(ffmpeg: PathBuf, dir: PathBuf, ids: Vec<String>, title: String, start: Option<PathBuf>) -> Self {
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
        let audio = if cfg!(test) { None } else { crate::audio::Audio::new(ffmpeg.clone()) };
        let mut p = Self {
            title,
            state: State::Waiting,
            error: None,
            played: 0.0,
            files: Vec::new(),
            idx: 0,
            proc: None,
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
            audio,
            volume: 1.0,
            quality,
            follow_live: !cfg!(test),
            dur: 0.0,
            keep_aspect: true,
            tail_once: false,
            frame_w: 640,
            frame_h: 360,
        };
        p.files = p.scan();
        if let Some(s) = start {
            p.idx = p.files.iter().position(|f| f == &s).unwrap_or_else(|| p.files.len().saturating_sub(1));
        } else {
            p.idx = p.files.len().saturating_sub(1);
        }
        p.spawn(0.0);
        p
    }

    pub fn stop(&mut self) {
        self.kill_proc();
    }

    fn kill_proc(&mut self) {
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

    /// 该房间的所有 flv，按修改时间升序
    fn scan(&self) -> Vec<PathBuf> {
        let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        for e in rd.flatten() {
            let path = e.path();
            let Ok(meta) = e.metadata() else { continue };
            let name = e.file_name().to_string_lossy().to_string();
            if meta.is_dir() {
                if Self::matches(&name, &self.ids) {
                    Self::walk(&path, 0, &mut found);
                }
            } else if path.extension().map(|x| x.eq_ignore_ascii_case("flv")).unwrap_or(false)
                && Self::matches(&name, &self.ids)
            {
                if let Ok(t) = meta.modified() { found.push((t, path)); }
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found.into_iter().map(|(_, p)| p).collect()
    }

    fn matches(name: &str, ids: &[String]) -> bool {
        let name = name.trim();
        if ids.iter().any(|i| name == i) { return true; }
        name.split(|c: char| c == '-' || c == '_' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .any(|seg| ids.iter().any(|i| seg == i))
    }

    fn walk(dir: &Path, depth: usize, out: &mut Vec<(std::time::SystemTime, PathBuf)>) {
        if depth > 3 { return; }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                Self::walk(&p, depth + 1, out);
            } else if p.extension().map(|x| x.eq_ignore_ascii_case("flv")).unwrap_or(false) {
                if let Ok(t) = m.modified() { out.push((t, p)); }
            }
        }
    }

    /// 当前文件是否还在被写入（30 秒内有改动）
    fn current_is_writing(&self) -> bool {
        self.files.get(self.idx)
            .and_then(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok())
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs() < 30)
            .unwrap_or(false)
    }

    fn refresh_files(&mut self) {        let cur = self.files.get(self.idx).cloned();
        let fresh = self.scan();
        self.files = fresh;
        if let Some(c) = cur.clone() {
            self.idx = self.files.iter().position(|f| f == &c)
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
        // 起播时如果目标文件还在录，直接跳到实时位置，别让用户从这场直播的第 0 秒开始看
        let mut offset = offset;
        let mut seek_tail = self.tail_once;
        self.tail_once = false;
        let total = probe_duration(&self.ffmpeg, &file).unwrap_or(0.0);
        self.dur = total;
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
        let (vf, fw, fh) = match (self.quality.target_height(), sw, sh) {
            (Some(h), w, sh) if w > 0 && sh > 0 => {
                let w2 = ((w * h / sh) / 2) * 2;
                (format!("scale={w2}:{h},fps={FPS}"), w2, h)
            }
            (None, w, sh) if w > 0 && sh > 0 => {
                (format!("scale={w}:{sh},fps={FPS}"), w, sh)
            }
            // 拿不到源分辨率：退回固定 16:9 补边，至少能播
            _ => (
                format!(
                    "scale=640:360:force_original_aspect_ratio=decrease,pad=640:360:(ow-iw)/2:(oh-ih)/2,fps={FPS}"
                ),
                640,
                360,
            ),
        };
        self.frame_w = fw;
        self.frame_h = fh;
        let frame_bytes = fw * fh * 4;
        let mut cmd = Command::new(&self.ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-re"]);
        if offset > 0.5 {
            cmd.args(["-ss", &format!("{offset:.2}")]);
        } else if seek_tail {
            cmd.args(["-sseof", "-2"]);
        }
        cmd.arg("-i")
            .arg(&file)
            .args(["-an", "-sn", "-vf", &vf, "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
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
                                Ok(()) => { let _ = tx.try_send(buf.clone()); }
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
            self.eof_at_size = self.files.get(self.idx)
                .and_then(|f| std::fs::metadata(f).ok())
                .map(|m| m.len())
                .unwrap_or(0);
            self.state = State::Waiting;
        }
    }

    /// 进度条拖动：从指定秒数重开当前切片（声音也一起对上）
    pub fn seek(&mut self, t: f64) {
        if self.files.is_empty() { return; }
        self.spawn(t.max(0.0));
    }

    /// 回到最新：切到最后一个切片，跳到实时位置。拖回去看完历史用这个追回来。
    pub fn jump_to_live(&mut self) {
        self.refresh_files();
        let Some(last) = self.files.len().checked_sub(1) else { return };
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
                if d > 2.0 { self.spawn(d - 2.0); } else { self.spawn(0.0); }
            }
        }
    }

    pub fn toggle_pause(&mut self) {        match self.state {
            State::Playing => {
                self.kill_proc();
                self.state = State::Paused;
            }
            State::Paused => {
                let offset = (self.played - 1.0).max(0.0);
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
        let mut latest = None;
        while let Ok(f) = self.rx.try_recv() {
            latest = Some(f);
        }
        match latest {
            Some(buf) => {
                self.frames += 1;
                self.played += 1.0 / FPS;
                self.pending = Some(buf);
                true
            }
            None => false,
        }
    }

    /// 解码进程退出 → 接下一个切片；顺带定期扫盘发现新切片。
    /// 跟界面无关，单测可以直接调。
    fn poll_state(&mut self) {
        let exited = matches!(self.proc.as_mut().map(|c| c.try_wait()), Some(Ok(Some(_))));
        if exited {
            self.proc = None;
            self.on_eof();
        }

        if self.last_scan.elapsed() >= SCAN_EVERY {
            self.last_scan = Instant::now();
            self.refresh_files();
            if self.state == State::Waiting {
                if self.idx + 1 < self.files.len() {
                    // 切片刚落盘就能接上
                    self.idx += 1;
                    self.spawn(0.0);
                } else if let Some(f) = self.files.get(self.idx) {
                    // 同一个文件还在写：攒够一段就续播，别一直干等切片
                    if let Ok(meta) = std::fs::metadata(f) {
                        let writing = meta.modified().ok()
                            .and_then(|t| t.elapsed().ok())
                            .map(|d| d.as_secs() < 30)
                            .unwrap_or(false);
                        if writing && meta.len() > self.eof_at_size + 4 * 1024 * 1024 {
                            let offset = (self.played - 1.0).max(0.0);
                            self.spawn(offset);
                        }
                    }
                }
            }
        }
    }

    pub fn tick(&mut self, ctx: &egui::Context) {
        self.pump();
        if let Some(buf) = self.pending.take() {
            let (w, h) = (self.frame_w, self.frame_h);
            if w > 0 && h > 0 && buf.len() == w * h * 4 {
                let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &buf);
                match &mut self.tex {
                    // 换分辨率时纹理要重建，尺寸对不上就直接丢掉旧的
                    Some(t) if t.size() == [w, h] => t.set(img, egui::TextureOptions::LINEAR),
                    _ => self.tex = Some(ctx.load_texture("rs-player-frame", img, egui::TextureOptions::LINEAR)),
                }
            }
        }

        self.poll_state();

        if self.state == State::Playing {
            ctx.request_repaint_after(Duration::from_millis(66));
        }
    }

    /// 画窗口，返回 false 表示用户关掉了
    pub fn ui(&mut self, ctx: &egui::Context) -> bool {
        let mut open = true;
        let tex_id = self.tex.as_ref().map(|t| t.id());
        let mut toggle = false;
        let mut new_vol = None;
        let mut new_quality = None;
        let mut seek_to = None;
        let mut jump_live = false;

        egui::Window::new(format!("{} · 播放", self.title))
            .id(egui::Id::new("rs_player_window"))
            .default_size([700.0, 480.0])
            // 别把最小宽度设大：竖屏源要无黑边就得能把窗口拉到很窄
            .min_size([160.0, 180.0])
            .resizable(true)
            .open(&mut open)
            .show(ctx, |ui| {
                // 底部栏用 panel 占住，剩下的区域才给画面；这样窗口缩到很矮也不会重叠
                egui::TopBottomPanel::bottom("rs_player_bar")
                    .show_separator_line(false)
                    .frame(egui::Frame::NONE)
                    .show_inside(ui, |ui| {
                ui.add_space(4.0);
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
                if let Some(p) = resp.interact_pointer_pos() {
                    if resp.dragged() || resp.clicked() {
                        let f = ((p.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0) as f64;
                        shown = f * dur;
                        if resp.drag_stopped() || resp.clicked() {
                            seek_to = Some(shown);
                        }
                    }
                }
                let track = egui::Rect::from_center_size(rect.center(), egui::vec2(rect.width(), 6.0));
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
                let knob = if resp.hovered() || resp.dragged() { 7.0 } else { 5.5 };
                painter.circle_filled(
                    egui::pos2(track.left() + track.width() * frac, track.center().y),
                    knob,
                    egui::Color32::from_gray(235),
                );
                ui.horizontal_wrapped(|ui| {
                    let label = if self.state == State::Paused { "▶ 继续" } else { "⏸ 暂停" };
                    if ui.button(label).clicked() { toggle = true; }
                    if ui.button("⏭ 回到最新").on_hover_text("跳到最后一个切片的实时位置").clicked() {
                        jump_live = true;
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
                            vis.widgets.inactive.fg_stroke.color = egui::Color32::from_gray(210);
                            vis.widgets.hovered.fg_stroke.color = egui::Color32::WHITE;
                            if ui.add(
                                egui::Slider::new(&mut v, 0.0..=1.0)
                                    .show_value(false)
                                    .text("音量"),
                            ).changed() {
                                new_vol = Some(v);
                            }
                        });
                    }
                    let mut q = self.quality;
                    ui.checkbox(&mut self.keep_aspect, "保持比例")
                        .on_hover_text("不勾就跟着窗口比例铺满，勾上按源比例居中（可能留黑边）");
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
                        new_quality = Some(q);
                    }
                    match self.state {
                        State::Waiting => {
                            if self.files.is_empty() {
                                ui.label(format!("{} 里还没有这个房间的录制文件，正在等待…", self.dir.display()));
                            } else if self.current_is_writing() {
                                ui.label("已追上录制进度，等下一个切片…");
                            } else {
                                ui.label("播放完毕");
                            }
                        }
                        State::Failed => {
                            if let Some(e) = &self.error {
                                ui.colored_label(egui::Color32::from_rgb(230, 90, 90), e);
                            }
                        }
                        _ => {}
                    }
                });
                    });

                // 画面吃满底部栏剩下的空间，纹理按源比例画在框里
                let rest = ui.available_size();
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2((rest.x - 4.0).max(80.0), rest.y.max(60.0)),
                    egui::Sense::hover(),
                );
                {
                    let painter = ui.painter();
                    painter.rect_filled(rect, 4.0, egui::Color32::from_gray(18));
                    if let Some(id) = tex_id {
                        let (dw, dh) = if self.keep_aspect {
                            fit(rect.width(), rect.height(), self.frame_w.max(1) as f32, self.frame_h.max(1) as f32)
                        } else {
                            (rect.width(), rect.height())
                        };
                        let draw = egui::Rect::from_center_size(rect.center(), egui::vec2(dw, dh));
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
            });

        // 播放窗开着时的键盘操作：空格暂停/继续、← → 各 10 秒、Esc 关窗
        if !ctx.wants_keyboard_input() {
            let none = egui::Modifiers::default();
            let (space, left, right, esc) = ctx.input_mut(|i| {
                let space = i.consume_key(none, egui::Key::Space);
                let left = i.consume_key(none, egui::Key::ArrowLeft);
                let right = i.consume_key(none, egui::Key::ArrowRight);
                let esc = i.consume_key(none, egui::Key::Escape);
                (space, left, right, esc)
            });
            if esc { open = false; }
            if space { self.toggle_pause(); }
            if left { let t = (self.played - 10.0).max(0.0); self.seek(t); }
            if right { self.seek(self.played + 10.0); }
        }

        if toggle { self.toggle_pause(); }
        if let Some(v) = new_vol { self.set_volume(v); }
        if let Some(t) = seek_to { self.seek(t); }
        if jump_live { self.jump_to_live(); }
        if let Some(q) = new_quality {
            self.quality = q;
            // 换档原地重开当前文件，接着刚才的位置播，不从 0 开始
            let at = self.played;
            self.spawn(at);
        }
        open
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.kill_proc();
    }
}

fn fit(max_w: f32, max_h: f32, src_w: f32, src_h: f32) -> (f32, f32) {
    if max_w <= 0.0 || max_h <= 0.0 { return (src_w, src_h); }
    let s = (max_w / src_w).min(max_h / src_h).max(0.1);
    (src_w * s, src_h * s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 播放窗口的布局要能在任意尺寸下画出来不 panic（底部栏用 panel 占位，不能和画面重叠）
    #[test]
    fn player_ui_renders_without_panic() {
        let (tx, rx) = sync_channel(1);
        let mut p = Player {
            title: "布局".to_string(),
            state: State::Waiting,
            error: None,
            played: 12.0,
            files: vec![PathBuf::from("x.flv")],
            idx: 0,
            proc: None,
            rx,
            tx,
            tex: None,
            dir: PathBuf::from("."),
            ids: vec!["1".to_string()],
            ffmpeg: PathBuf::from("ffmpeg.exe"),
            last_scan: Instant::now(),
            frames: 0,
            pending: None,
            eof_at_size: 0,
            audio: None,
            volume: 1.0,
            quality: Quality::Source,
            follow_live: false,
            dur: 60.0,
            keep_aspect: true,
            tail_once: false,
            frame_w: 1080,
            frame_h: 1920,
        };
        let ctx = egui::Context::default();
        for size in [(700.0, 480.0), (240.0, 700.0), (900.0, 200.0)] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(size.0, size.1))),
                ..Default::default()
            };
            // 跑两帧，第二帧才是稳定布局
            let _ = ctx.run(input.clone(), |ctx| { p.ui(ctx); });
            let _ = ctx.run(input, |ctx| { p.ui(ctx); });
        }
    }

    /// 这些测试都要真实 ffmpeg。缺了就直接失败：它们本来就是 `#[ignore]` 手动跑的，
    /// 静默 return 只会让 cargo 记一个「什么都没验的 ok」。
    fn ffmpeg_path_required() -> PathBuf {
        std::env::var("RS_TEST_FFMPEG")
            .map(PathBuf::from)
            .ok()
            .filter(|p| p.is_file())
            .unwrap_or_else(|| panic!("请设置 RS_TEST_FFMPEG 指向 ffmpeg.exe（这些是真实解码测试）"))
    }

    fn ffprobe_bin(ff: &Path) -> PathBuf {
        let name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };
        ff.with_file_name(name)
    }

    /// 读视频流真实宽高。断言要靠它推导，不能再写死 1080×1920 这类常量。
    fn probe_size(ff: &Path, p: &Path) -> Option<(usize, usize)> {
        let out = Command::new(ffprobe_bin(ff))
            .args(["-v", "error", "-select_streams", "v:0",
                   "-show_entries", "stream=width,height", "-of", "csv=p=0"])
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
    fn probe_fps(ff: &Path, p: &Path) -> f64 {
        let out = Command::new(ffprobe_bin(ff))
            .args(["-v", "error", "-select_streams", "v:0",
                   "-show_entries", "stream=r_frame_rate", "-of", "csv=p=0"])
            .arg(p)
            .output();
        let s = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        let mut parts = s.split('/');
        let num: f64 = parts.next().unwrap_or("").parse().unwrap_or(0.0);
        let den: f64 = parts.next().and_then(|d| d.parse().ok()).unwrap_or(1.0);
        if num > 0.0 && den > 0.0 && num / den > 1.0 { num / den } else { 30.0 }
    }

    /// 竖屏素材：优先 `RS_TEST_CLIP_A` 指向的真实录播，没设置就现场造 1080×1920。
    fn clip_vertical(ff: &Path) -> PathBuf {
        clip_or_make(ff, "RS_TEST_CLIP_A", "fixture_vertical.flv", 30, 1080, 1920, 0)
    }

    /// PK 横屏素材：优先 `RS_TEST_CLIP_B`，没设置就现场造 1600×1280。
    fn clip_pk(ff: &Path) -> PathBuf {
        clip_or_make(ff, "RS_TEST_CLIP_B", "fixture_pk.flv", 30, 1600, 1280, 120)
    }

    /// 「有真素材就用真素材，没有就造一份同规格的」。
    /// 造出来的是 testsrc2 画面 + 正弦音，规格由参数决定，所以任何只装了 ffmpeg
    /// 的机器都能跑，不需要人肉准备录像。生成物缓存在 %TEMP%/rs_test_fixtures，
    /// 规格对得上就复用，省掉每次重编码。
    fn clip_or_make(ff: &Path, env: &str, name: &str, secs: u32, w: u32, h: u32, hue: u32) -> PathBuf {
        if let Some(p) = std::env::var(env).ok().map(PathBuf::from).filter(|p| p.is_file()) {
            return p;
        }
        let dir = std::env::temp_dir().join("rs_test_fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join(name);
        let reusable = out.is_file()
            && probe_size(ff, &out) == Some((w as usize, h as usize))
            && probe_duration(ff, &out).map(|d| d >= secs as f64 - 1.0).unwrap_or(false);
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
            ff, root.clone(), vec!["1743783069".to_string()], "画质".to_string(), Some(a), Quality::Source,
        );
        assert_eq!(p.state, State::Playing, "起播失败：{:?}", p.error);
        assert_eq!((p.frame_w, p.frame_h), (w as usize, h as usize), "原始分辨率档尺寸不对");

        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(10) && p.played < 2.0 {
            if !p.pump() { std::thread::sleep(Duration::from_millis(5)); }
            p.poll_state();
        }
        let before = p.played;
        assert!(before >= 1.5, "没播到 2 秒：{before}");

        p.quality = Quality::P360;
        p.spawn(before);
        println!("换档前 {before:.2}s {w}x{h} → 换档后 {:.2}s {}x{}", p.played, p.frame_w, p.frame_h);

        assert_eq!((p.frame_w, p.frame_h), (exp_w, exp_h), "360p 应按源比例出 {exp_w}×{exp_h}");
        assert!((p.played - before).abs() < 0.05, "换档后位置跳了：{before:.2} → {:.2}", p.played);

        // 换档后还能继续出帧
        let t = Instant::now();
        let mut got = 0;
        while t.elapsed() < Duration::from_secs(6) && got < 5 {
            if p.pump() { got += 1; } else { std::thread::sleep(Duration::from_millis(5)); }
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
        assert!(off > dur * 0.5, "不该从第 0 秒附近开始，实测 {off:.1} / 总长 {dur:.1}");
        assert!((off - (dur - 2.0)).abs() < 1.5, "起播 {off:.1} 应接近 {:.1}", dur - 2.0);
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
            ff, root.clone(), vec!["1743783069".to_string()], "拖动".to_string(), Some(a), Quality::P720,
        );
        assert_eq!(p.state, State::Playing, "起播失败：{:?}", p.error);
        println!("第 1 个切片时长={:.1}s 尺寸={}x{}", p.dur, p.frame_w, p.frame_h);

        // 播 2 秒后拖到 8 秒
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(8) && p.played < 2.0 {
            if !p.pump() { std::thread::sleep(Duration::from_millis(5)); }
            p.poll_state();
        }
        p.seek(8.0);
        assert!((p.played - 8.0).abs() < 0.05, "拖动后位置应为 8 秒，实测 {:.2}", p.played);

        let t1 = Instant::now();
        let mut got = 0;
        while t1.elapsed() < Duration::from_secs(8) && got < 5 {
            if p.pump() { got += 1; } else { std::thread::sleep(Duration::from_millis(5)); }
            p.poll_state();
        }
        assert!(got >= 5, "拖动后没有画面：{got}");

        // 回到最新：应该切到第二个切片并贴到尾部
        p.jump_to_live();
        println!(
            "回到最新后：第 {}/{} 个文件 位置={:.2}s 时长={:.1}s 尺寸={}x{}",
            p.idx + 1, p.files.len(), p.played, p.dur, p.frame_w, p.frame_h
        );
        assert_eq!(p.idx, 1, "应该切到最后一个切片");
        assert!(p.played > p.dur - 4.0, "应贴到尾部，位置 {:.2} 总长 {:.1}", p.played, p.dur);

        let t2 = Instant::now();
        let mut got2 = 0;
        while t2.elapsed() < Duration::from_secs(8) && got2 < 5 {
            if p.pump() { got2 += 1; } else { std::thread::sleep(Duration::from_millis(5)); }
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
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-pix_fmt", "yuv420p",
                   "-c:a", "aac", "-b:a", "96k", "-shortest", "-y"])
            .arg(out)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        assert!(st.map(|s| s.success()).unwrap_or(false), "生成测试片段失败：{}", out.display());
    }

    /// 画布中间一行非黑像素的宽度，用来判断画面是补边还是铺满
    fn span_mid_row(buf: &[u8], w: usize, h: usize) -> (usize, usize) {
        let y = h / 2;
        let mut left = None;
        let mut right = 0usize;
        for x in 0..w {
            let i = (y * w + x) * 4;
            if buf[i] > 20 || buf[i + 1] > 20 || buf[i + 2] > 20 {
                if left.is_none() { left = Some(x); }
                right = x;
            }
        }
        (left.unwrap_or(0), right)
    }

    /// 把一帧等比缩放并居中贴到 640×360 黑底上，只给演示编码用
    fn pad_to_640(buf: &[u8], sw: usize, sh: usize) -> Vec<u8> {
        let (dw, dh) = (640usize, 360usize);
        let mut out = vec![0u8; dw * dh * 4];
        if sw == 0 || sh == 0 || buf.len() < sw * sh * 4 { return out; }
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
    fn switching_clips_keeps_frames_flowing() {        let ff = ffmpeg_path_required();
        let root = std::env::temp_dir().join("rs_player_switch_test");
        let _ = std::fs::remove_dir_all(&root);
        let room_dir = root.join("测试主播-1743783069");
        std::fs::create_dir_all(&room_dir).unwrap();

        let a = room_dir.join("测试主播_261205-010000_a.flv");
        let b = room_dir.join("测试主播_261205-010030_b.flv");
        make_clip(&ff, &a, 4, 0);
        std::thread::sleep(Duration::from_millis(1100)); // 让 mtime 明确分先后
        make_clip(&ff, &b, 4, 120);

        let mut p = Player::start(ff, root.clone(), vec!["1743783069".to_string()], "测试".to_string(), Some(a));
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
                    if gap > max_gap { max_gap = gap; }
                    if p.idx == 1 && switch_gap.is_zero() { switch_gap = gap; }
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
        println!("期望帧数≈{expect:.0}（2×4 秒 × 30fps），要求 ≥{:.0}", expect * 0.4);

        assert!(p.idx == 1, "没有自动切到第二个切片，停在 idx={}", p.idx);
        assert!(frames as f64 >= expect * 0.4, "帧数太少：{frames}（期望≈{expect:.0}）");
        assert!(max_gap < Duration::from_millis(1200), "切换处出现长空档：{max_gap:?}");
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
        make_clip_sized(&ff, &a, 4, wa, ha, 0);        // 单人竖屏
        std::thread::sleep(Duration::from_millis(1100));
        make_clip_sized(&ff, &b, 4, wb, hb, 120);      // PK 双人横屏

        let mut p = Player::start_with(
            ff, root.clone(), vec!["1743783069".to_string()], "PK测试".to_string(), Some(a), Quality::Source,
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
                if frames > 0 && gap > max_gap { max_gap = gap; }
                last = now;
                frames += 1;
                let idx = p.idx;
                let (fw, fh) = (p.frame_w, p.frame_h);
                if let Some(buf) = p.pending.take() {
                    if buf.len() != fw * fh * 4 { bad_len += 1; }
                    if p.played > 1.0 {
                        let (l, r) = span_mid_row(&buf, fw, fh);
                        if idx == 0 && span_a == 0 { span_a = r.saturating_sub(l); size_a = (fw, fh); }
                        if idx == 1 && span_b == 0 { span_b = r.saturating_sub(l); size_b = (fw, fh); }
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
        assert!(max_gap < Duration::from_millis(1200), "切换处空档过大：{max_gap:?}");
        // 画布必须等于「素材本身」的宽高（这里就是生成时用的那组尺寸）
        assert_eq!(size_a, (wa as usize, ha as usize), "竖屏段画布应与源一致，实测 {size_a:?}");
        assert_eq!(size_b, (wb as usize, hb as usize), "PK 段画布应与源一致，实测 {size_b:?}");
        // 内容宽度不再是"是否铺满 16:9"的判据，只确认不是整行黑的
        assert!(span_a as f32 > wa as f32 * 0.5, "竖屏内容宽异常，实测 {span_a}");
        assert!(span_b as f32 > wb as f32 * 0.5, "PK 内容宽异常，实测 {span_b}");
        let expect = 8.0 * 30.0;
        assert!(frames as f64 >= expect * 0.4, "帧数太少：{frames}（期望≈{expect:.0}）");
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
            let n = match s.read(&mut buf) { Ok(0) => break, Ok(n) => n, Err(_) => break };
            if d.write_all(&buf[..n]).is_err() { break; }
            let _ = d.flush();
            written += n as u64;
            let target = Duration::from_secs_f64(written as f64 / rate as f64);
            let el = t0.elapsed();
            if target > el { std::thread::sleep(target - el); }
        }
    }

    /// 从真实录制文件里切一段，保持原分辨率/码率/GOP（-c copy，不重编码）
    fn cut_copy(ff: &Path, src: &Path, out: &Path, secs: u32) {        let _ = std::fs::remove_file(out);
        let st = Command::new(ff)
            .args(["-hide_banner", "-loglevel", "error", "-t", &secs.to_string()])
            .arg("-i").arg(src)
            .args(["-c", "copy", "-y"])
            .arg(out)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        assert!(st.map(|s| s.success()).unwrap_or(false), "截取真实片段失败：{}", src.display());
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

        let mut p = Player::start(ff, root.clone(), vec!["1743783069".to_string()], "真实切换".to_string(), Some(a));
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
                    if gap > max_gap { max_gap = gap; }
                    if p.idx == 1 && gap_at_switch.is_zero() { gap_at_switch = gap; }
                }
                last = now;
                frames += 1;
                let idx = p.idx;
                let (fw, fh) = (p.frame_w, p.frame_h);
                if let Some(buf) = p.pending.take() {
                    if buf.len() != fw * fh * 4 { bad_len += 1; }
                    if p.played > 2.0 {
                        let (l, r) = span_mid_row(&buf, fw, fh);
                        if idx == 0 && span_a == 0 { span_a = r.saturating_sub(l); size_a = (fw, fh); }
                        if idx == 1 && span_b == 0 { span_b = r.saturating_sub(l); size_b = (fw, fh); }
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
        assert!(max_gap < Duration::from_millis(1200), "切换处空档过大：{max_gap:?}");
        // 画布必须等于各段素材自己的宽高
        assert_eq!(size_a, (wa, ha), "首段画布应与源 {wa}×{ha} 一致，实测 {size_a:?}");
        assert_eq!(size_b, (wb, hb), "次段画布应与源 {wb}×{hb} 一致，实测 {size_b:?}");
        // 内容宽度按「自己宽度的比例」判，不再比较两段谁更宽（那是素材属性，不是播放器行为）
        assert!(span_a as f32 > wa as f32 * 0.4, "首段几乎全是黑的：{span_a}");
        assert!(span_b as f32 > wb as f32 * 0.4, "次段几乎全是黑的：{span_b}");
        let expect = 24.0 * 30.0;
        assert!(frames as f64 >= expect * 0.4, "帧数太少：{frames}（期望≈{expect:.0}）");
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
            ff, root.clone(), vec!["1743783069".to_string()], "边录边播".to_string(), Some(a.clone()), Quality::P720,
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
                    if gap > max_gap { max_gap = gap; }
                    if gap > Duration::from_millis(800) { waits += 1; }
                }
                last = now;
                frames += 1;
                let (fw, fh) = (p.frame_w, p.frame_h);
                if let Some(buf) = p.pending.take() {
                    if buf.len() != fw * fh * 4 { bad_len += 1; }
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
            max_gap, p.idx + 1, p.state
        );

        assert_eq!(bad_len, 0, "出现长度和当前尺寸不匹配的帧");
        assert_eq!(p.idx, 1, "没有切到 PK 之后的切片");
        // 24 秒素材 × 30fps ≈ 720 帧；边录边播会丢一部分，只要求 40%
        let expect = 24.0 * 30.0;
        assert!(frames as f64 >= expect * 0.4, "帧数太少：{frames}（期望≈{expect:.0}），边录边播丢内容过多");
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
        if let Some(dir) = out.parent() { let _ = std::fs::create_dir_all(dir); }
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
                "-hide_banner", "-loglevel", "error",
                "-f", "rawvideo", "-pix_fmt", "rgba",
                "-s", "640x360", "-r", "15", "-i", "-",
                "-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p", "-y",
            ])
            .arg(&out)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动编码器失败");
        let mut sink = enc.stdin.take().unwrap();

        let mut p = Player::start_with(
            ff, root.clone(), vec!["1743783069".to_string()], "演示".to_string(), Some(a), Quality::P360,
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
                let size = if buf.len() == cur.0 * cur.1 * 4 { cur } else { last_size };
                if buf.len() != size.0 * size.1 * 4 { continue; }
                last_size = size;
                // 演示片的编码器只吃固定 640×360，等比缩放进黑底
                let frame = if size == (640, 360) { buf } else { pad_to_640(&buf, size.0, size.1) };
                sink.write_all(&frame).unwrap();
                written += 1;
                any = true;
                let now = Instant::now();
                if written % 30 == 1 {
                    println!("t={:>5.2}s 第{}个文件 状态={:?}", began.elapsed().as_secs_f32(), p.idx + 1, p.state);
                }
                last = now;
            }
            if !any { std::thread::sleep(Duration::from_millis(3)); }
            if p.state == State::Waiting && last.elapsed() > Duration::from_millis(1200) { break; }
        }
        drop(sink);
        let st = enc.wait().unwrap();
        println!("写入帧数={written} 编码器退出={:?} 输出={}", st, out.display());
        assert!(st.success(), "编码失败");
        // 2×8 秒、30fps ≈ 480 帧，只要求 40%
        assert!(written as f64 >= 16.0 * 30.0 * 0.4, "录制帧数太少：{written}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
