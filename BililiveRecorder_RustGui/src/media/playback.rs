use super::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 播放器只认这十来个动作，FLV 和 fMP4 都能提供。
/// AV1 走 HLS，落盘是 mp4；AVC/HEVC 是 FLV，所以两个容器都得能喂给同一个播放线程。
pub trait MediaStreamSrc: Send {
    fn codec(&self) -> Option<MediaCodec>;
    fn config(&self) -> &[u8];
    fn frames(&self) -> &[MediaDiskFrame];
    fn poll(&mut self) -> Result<usize, String>;
    fn read_frame(&mut self, i: usize) -> Result<Vec<u8>, String>;
    fn idle(&self) -> Duration;
    fn duration(&self) -> f64;
    fn fps(&self) -> f64;
    fn keyframe_at(&self, t: f64) -> usize;
    fn probe_size(&mut self) -> Result<(usize, usize), String>;
}
impl MediaStreamSrc for MediaFlvStream {
    fn codec(&self) -> Option<MediaCodec> {
        self.codec
    }
    fn config(&self) -> &[u8] {
        &self.config
    }
    fn frames(&self) -> &[MediaDiskFrame] {
        &self.frames
    }
    fn poll(&mut self) -> Result<usize, String> {
        MediaFlvStream::poll(self)
    }
    fn read_frame(&mut self, i: usize) -> Result<Vec<u8>, String> {
        MediaFlvStream::read_frame(self, i)
    }
    fn idle(&self) -> Duration {
        MediaFlvStream::idle(self)
    }
    fn duration(&self) -> f64 {
        MediaFlvStream::duration(self)
    }
    fn fps(&self) -> f64 {
        MediaFlvStream::fps(self)
    }
    fn keyframe_at(&self, t: f64) -> usize {
        MediaFlvStream::keyframe_at(self, t)
    }
    fn probe_size(&mut self) -> Result<(usize, usize), String> {
        MediaFlvStream::probe_size(self)
    }
}
impl MediaStreamSrc for MediaMp4Stream {
    fn codec(&self) -> Option<MediaCodec> {
        self.codec
    }
    fn config(&self) -> &[u8] {
        &self.config
    }
    fn frames(&self) -> &[MediaDiskFrame] {
        &self.frames
    }
    fn poll(&mut self) -> Result<usize, String> {
        MediaMp4Stream::poll(self)
    }
    fn read_frame(&mut self, i: usize) -> Result<Vec<u8>, String> {
        MediaMp4Stream::read_frame(self, i)
    }
    fn idle(&self) -> Duration {
        MediaMp4Stream::idle(self)
    }
    fn duration(&self) -> f64 {
        MediaMp4Stream::duration(self)
    }
    fn fps(&self) -> f64 {
        MediaMp4Stream::fps(self)
    }
    fn keyframe_at(&self, t: f64) -> usize {
        MediaMp4Stream::keyframe_at(self, t)
    }
    fn probe_size(&mut self) -> Result<(usize, usize), String> {
        MediaMp4Stream::probe_size(self)
    }
}
/// 按文件头认容器：FLV 是 `FLV`，HLS 录制是 `....ftyp`
pub fn open_stream(path: &Path) -> Result<Box<dyn MediaStreamSrc>, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("打不开 {}：{e}", path.display()))?;
    let mut head = [0u8; 8];
    read_some(&mut f, 0, &mut head).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
    drop(f);
    if &head[0..3] == b"FLV" {
        Ok(Box::new(MediaFlvStream::open(path)?))
    } else {
        Ok(Box::new(MediaMp4Stream::open(path)?))
    }
}
/// 一次播放任务：后台线程按帧自己的时间戳把 RGBA 送进通道
pub struct MediaPlayback {
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    pub width: usize,
    pub height: usize,
    pub fps: f64,
    pub duration: f64,
    /// 实际起播时刻（落在关键帧上，可能比请求的 offset 早一个 GOP）
    pub start: f64,
}
impl MediaPlayback {
    /// 起播。先把已经录下来的部分扫一遍（要马上知道宽高好建纹理），再交给后台线程
    /// 一边播一边追。`max_h` 是显示档位的目标高度，None 表示按原始分辨率出图。
    pub fn start(
        file: PathBuf,
        offset: f64,
        max_h: Option<usize>,
        tx: SyncSender<Vec<u8>>,
    ) -> Result<Self, String> {
        let mut st = open_stream(&file)?;
        // 先把定时器精度提上来，sleep 才不会按 15.6ms 一跳
        raise_timer_resolution();
        st.poll()?;
        // 正在录的文件刚开播时可能还没有视频帧，等一小会儿（最多 3 秒）
        let t = Instant::now();
        while st.frames().is_empty() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(100));
            if st.poll()? > 0 {
                break;
            }
        }
        if st.frames().is_empty() {
            return Err("文件里还没有视频帧".into());
        }
        let (sw, sh) = st.probe_size()?;
        let fps_now = st.fps();
        let px_rate = (sw * sh) as f64 * fps_now;
        // 纯软解的上限。1080p60 解码是 14ms/帧，帧预算 16.7ms，靠边但能长期跑；
        // 再往上（4K、1080p120）就真的陪不起了，交给 ffmpeg 多线程/硬解。
        // 留一点余量：探测出来的帧率是 (帧数-1)/时长，59.94 会算成 60.03
        const RUST_MAX_PX_RATE: f64 = 1920.0 * 1080.0 * 63.0;
        if px_rate > RUST_MAX_PX_RATE {
            return Err(format!(
                "源是 {sw}x{sh}@{fps_now:.0}，纯 Rust 软解陪不起（上限 1080p60），已交给 ffmpeg"
            ));
        }
        let start = st.keyframe_at(offset);
        let start_pts = st.frames()[start].pts;
        // 出画起点与解码起点分开：关键帧只是为了"能解开"，目标时间之前那些帧
        // 只喂解码器、不出图。否则拖到 25 秒会停在 21 秒那个关键帧上，差半个 GOP。
        let last_pts = st.frames().last().map(|f| f.pts).unwrap_or(start_pts);
        let play_from = if offset.is_finite() && offset > start_pts && offset < last_pts {
            offset
        } else {
            start_pts
        };
        let (width, height) = scaled_size(sw, sh, max_h);
        let fps = fps_now;
        let duration = st.duration();
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (s, d) = (Arc::clone(&stop), Arc::clone(&done));
        let handle =
            std::thread::spawn(move || play_loop(st, start, play_from, width, height, tx, s, d));
        Ok(Self {
            stop,
            done,
            handle: Some(handle),
            width,
            height,
            fps,
            duration,
            start: play_from,
        })
    }
    /// 后台线程是否已经把这一片播完
    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
impl Drop for MediaPlayback {
    fn drop(&mut self) {
        self.stop();
    }
}
/// 起播后一直跟着文件走：播到当前末尾就等，文件长了就接着播。
/// 只有文件 10 秒没再变长，才认为这段录完了。
/// 把系统定时器精度提到 1ms。
/// Windows 默认 15.6ms，`sleep(6ms)` 实际会睡 15.6ms —— 按帧排节拍的播放器
/// 会被这个粒度直接拖掉三分之一帧率（HEVC 1080p60 只有 48 帧就是这么来的）。
#[cfg(windows)]
pub fn raise_timer_resolution() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeBeginPeriod(uperiod: u32) -> u32;
        }
        unsafe {
            timeBeginPeriod(1);
        }
    });
}
#[cfg(not(windows))]
pub fn raise_timer_resolution() {}
pub fn play_loop(
    mut st: Box<dyn MediaStreamSrc>,
    start: usize,
    play_from: f64,
    ow: usize,
    oh: usize,
    tx: SyncSender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
) {
    let Some(codec) = st.codec() else {
        done.store(true, Ordering::Relaxed);
        return;
    };
    let mut dec = match MediaDecoder::new(codec) {
        Ok(d) => d,
        Err(_) => {
            done.store(true, Ordering::Relaxed);
            return;
        }
    };
    // 序列头先推一遍，别指望每段流都把 SPS/PPS 塞在关键帧里
    let cfg = st.config().to_vec();
    if !cfg.is_empty() {
        let _ = dec.push(&cfg, 0);
    }
    // 转 RGBA 单独一条线程。1080p60 是解码 14ms + 转换 3ms，串在一根线程上 17ms，
    // 比 16.7ms 的帧预算还长 —— 那就一定会越播越落后，看起来就是「卡」。
    // 拆开之后解码线程只付解码那一段，落后的时间能自己收回来。
    // 队列给两格：转换几乎总是跟得上，只有真的忙不过来才反压解码，绝不悄悄丢帧。
    // （试过加到四格，帧间隔分布没有任何变化，说明批次不是反压造成的，故保持两格。）
    let (ytx, yrx) = std::sync::mpsc::sync_channel::<MediaYuv>(2);
    let conv_stop = Arc::new(AtomicBool::new(false));
    let converter = {
        let conv_stop = Arc::clone(&conv_stop);
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut rgba = vec![0u8; ow * oh * 4];
            while let Ok(y) = yrx.recv() {
                if conv_stop.load(Ordering::Relaxed) {
                    break;
                }
                to_rgba_scaled(&y, &mut rgba, ow, oh);
                // 不丢帧：节拍已经在按 pts 限速，这里再丢就是白白少显示一帧。
                // 队列满就等一会儿再塞，但得盯着停止标志：UI 线程在 join 我们时不会再取帧，
                // 之前直接 send 会永远卡在满队列上，点 X 关窗 / 暂停就整个界面冻住。
                if !super::send_or_stop(&tx, rgba.clone(), &conv_stop) {
                    break;
                }
            }
        })
    };
    let mut base = 0.0f64;
    let mut t0 = Instant::now();
    let mut started = false;
    let mut i = start;
    // 文件多久不增长就判定这段录完
    const IDLE_DONE: Duration = Duration::from_secs(10);
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if st.poll().is_err() {
            break;
        }
        while i < st.frames().len() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let fr = st.frames()[i];
            // 出画起点之前：只喂解码器，不出图。这些帧是关键帧到目标时间之间的
            // 参考帧，跳过它们画面就解不出来，显示它们又会让"拖到 25 秒"变成 21 秒。
            if !started && fr.pts + 1e-6 < play_from {
                if let Ok(raw) = st.read_frame(i) {
                    let _ = dec.push(&raw, (fr.pts * 1000.0) as i64);
                }
                i += 1;
                continue;
            }
            if !started {
                started = true;
                t0 = Instant::now();
                base = fr.pts;
            }
            // 按帧自己的时间戳排节拍：快就等，慢就直接送（不补帧、不积压）
            let target = Duration::from_secs_f64((fr.pts - base).max(0.0));
            let now = t0.elapsed();
            if target > now + Duration::from_millis(2) {
                std::thread::sleep(target - now - Duration::from_millis(1));
            }
            // 最后一毫秒自旋对齐：sleep 再准也有 1ms 抖动，60 帧攒下来就是肉眼可见的顿
            while t0.elapsed() < target {
                std::hint::spin_loop();
            }
            if let Ok(raw) = st.read_frame(i)
                && let Ok(frames) = dec.push(&raw, (fr.pts * 1000.0) as i64)
            {
                for y in frames {
                    // 同样不能死等：被叫停时立刻放掉，别卡在满队列上
                    if !super::send_or_stop(&ytx, y, &stop) {
                        break;
                    }
                }
            }
            i += 1;
        }
        // 追平了：还在录就等新数据，不录了就收尾
        if i >= st.frames().len() {
            if st.idle() >= IDLE_DONE {
                break;
            }
            // 轮询要密：30 帧的片子每帧只有 33ms，睡 40ms 会把节奏拖成 25 帧
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    if !stop.load(Ordering::Relaxed) {
        for y in dec.flush() {
            if !super::send_or_stop(&ytx, y, &stop) {
                break;
            }
        }
    }
    drop(ytx);
    conv_stop.store(true, Ordering::Relaxed);
    let _ = converter.join();
    done.store(true, Ordering::Relaxed);
}
