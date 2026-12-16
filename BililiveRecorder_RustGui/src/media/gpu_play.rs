//! 硬解播放线程：和 `playback::play_loop` 同一套节拍与追赶逻辑，
//! 区别只在解码那一步 —— 这里出的是显卡上的 BGRA 纹理，不再转 CPU 的 RGBA。
//!
//! 线程分工：本文件跑在后台线程，只管解码；纹理交给 UI 线程做 interop 上屏。
//! 解码器只在本线程创建和喂养，跨线程传的只有已经解完的那张纹理引用。

use super::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 一次硬解播放任务
pub struct MediaGpuPlayback {
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    /// 后台线程建解码器失败的原因
    err: Arc<std::sync::Mutex<Option<String>>>,
    handle: Option<JoinHandle<()>>,
    pub width: usize,
    pub height: usize,
    pub fps: f64,
    pub duration: f64,
    /// 实际起播时刻（落在关键帧上，可能比请求的 offset 早一个 GOP）
    pub start: f64,
}

impl MediaGpuPlayback {
    /// 起播。`offset` 是秒，`Infinity` 表示直接落到文件末尾（跟播正在录的片子用）。
    pub fn start(
        file: PathBuf,
        offset: f64,
        dev: MediaGpuDevice,
        tx: SyncSender<MediaGpuFrame>,
    ) -> Result<Self, String> {
        let mut st = open_stream(&file)?;
        raise_timer_resolution();
        st.poll()?;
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
        if sw == 0 || sh == 0 {
            return Err("探不出分辨率".into());
        }
        let codec = st.codec().ok_or("认不出视频编码")?;
        let fps_now = st.fps();
        let duration = st.duration();
        let start = st.keyframe_at(offset);
        let start_pts = st.frames()[start].pts;
        let last_pts = st.frames().last().map(|f| f.pts).unwrap_or(start_pts);
        let play_from = if offset.is_finite() && offset > start_pts && offset < last_pts {
            offset
        } else {
            start_pts
        };
        // 直接把参数集、解码器建起来：建不起来就别占着位置，让上层回退
        let cfg = st.config().to_vec();
        if std::env::var_os("RS_GPU_DEBUG").is_some() {
            let f0 = st.frames().first().map(|f| (f.pts, f.key, f.len));
            let kf = st.frames().iter().take(6).filter(|f| f.key).count();
            let hex = |b: &[u8]| {
                b.iter()
                    .take(24)
                    .map(|x| format!("{x:02X}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let head = st
                .read_frame(start)
                .map(|d| hex(&d))
                .unwrap_or_else(|_| "读失败".into());
            eprintln!("[gpu] seq({}) = {}", cfg.len(), hex(&cfg));
            eprintln!("[gpu] 首包 = {head}");
            eprintln!(
                "[gpu] seq={} 字节 首帧={:?} 帧数={} 起播索引={} 前6帧里关键帧={}",
                cfg.len(),
                f0,
                st.frames().len(),
                start,
                kf
            );
        }
        let seq = if cfg.is_empty() { None } else { Some(cfg) };
        let fps_u = fps_now.round().max(1.0) as u32;
        let dev2 = dev.clone();
        // 不在这里预先建一次解码器探尺寸：MF 激活一次要几十到上百毫秒，
        // 而真正的输出尺寸由解码线程协商，上屏器按帧自带的宽高走就行
        let (dw, dh) = (sw as u32, sh as u32);

        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let err = Arc::new(std::sync::Mutex::new(None::<String>));
        let (s, d, e) = (Arc::clone(&stop), Arc::clone(&done), Arc::clone(&err));
        // 解码器在线程里建（COM 对象别跨套间搬）。这里**不等**它建好：
        // 激活一次 MF 解码器要 80~100ms，等在 UI 线程上就是拖动时的一下顿。
        // 建不起来时把原因写进 err，上层下一拍看到就退回纯软解。
        let handle = std::thread::spawn(move || {
            play_loop(
                st,
                dev2,
                codec,
                seq,
                (dw, dh),
                fps_u,
                start,
                play_from,
                tx,
                s,
                d,
                e,
            )
        });
        Ok(Self {
            stop,
            done,
            err,
            handle: Some(handle),
            width: dw as usize,
            height: dh as usize,
            fps: fps_now,
            duration,
            start: play_from,
        })
    }

    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    /// 后台建解码器失败了？返回失败原因
    pub fn take_error(&self) -> Option<String> {
        self.err.lock().ok().and_then(|mut e| e.take())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MediaGpuPlayback {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn play_loop(
    mut st: Box<dyn MediaStreamSrc>,
    dev: MediaGpuDevice,
    codec: MediaCodec,
    seq: Option<Vec<u8>>,
    (dw, dh): (u32, u32),
    fps: u32,
    start: usize,
    play_from: f64,
    tx: SyncSender<MediaGpuFrame>,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    err: Arc<std::sync::Mutex<Option<String>>>,
) {
    // 解码线程自己进 COM。主线程被窗口系统占了 STA，这里必须补一次
    com_init();
    let mut dec = match MediaGpuDecoder::new(&dev.dev, &dev.ctx, codec, dw, dh, fps, seq.as_deref())
    {
        Some(d) => d,
        None => {
            if let Ok(mut e) = err.lock() {
                *e = Some(format!("{codec:?} 建不起硬解器"));
            }
            done.store(true, Ordering::Relaxed);
            return;
        }
    };
    let fdur = 10_000_000i64 / fps.max(1) as i64;
    // 这个 MF 解码器只认 AnnexB，而且要求参数集内联在样张里（sequence header
    // 属性会被忽略）。切片的第一个样张如果是 SEI 开头、不带 SPS/PPS，
    // 解码器就一直不吐帧 —— 表现就是播放器黑屏。第一帧前面补一次序列头。
    let mut inject = seq.clone();
    let mut base = 0.0f64;
    let mut t0 = Instant::now();
    let mut started = false;
    let mut i = start;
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
            // 出画起点之前只喂不出：这些是参考帧，跳过去画面就解不出来
            if !started && fr.pts + 1e-6 < play_from {
                if let Ok(raw) = st.read_frame(i) {
                    let raw = match inject.take() {
                        Some(p) => [p, raw].concat(),
                        None => raw,
                    };
                    let _ = dec.decode(&raw, (fr.pts * 1000.0) as i64, fdur);
                }
                i += 1;
                continue;
            }
            if !started {
                started = true;
                t0 = Instant::now();
                base = fr.pts;
            }
            let target = Duration::from_secs_f64((fr.pts - base).max(0.0));
            let now = t0.elapsed();
            if target > now + Duration::from_millis(2) {
                std::thread::sleep(target - now - Duration::from_millis(1));
            }
            while t0.elapsed() < target {
                std::hint::spin_loop();
            }
            let fed = st.read_frame(i).ok().map(|raw| match inject.take() {
                Some(p) => [p, raw].concat(),
                None => raw,
            });
            if let Some(raw) = fed
                && let Some(f) = dec.decode(&raw, (fr.pts * 1000.0) as i64, fdur)
            {
                // 对方不要了，或者被叫停了（关窗 / 暂停时主线程正 join 我们，不会再取帧），收工
                if !super::send_or_stop(&tx, f, &stop) {
                    done.store(true, Ordering::Relaxed);
                    return;
                }
            }
            i += 1;
        }
        if i >= st.frames().len() {
            if st.idle() >= IDLE_DONE {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    done.store(true, Ordering::Relaxed);
}
