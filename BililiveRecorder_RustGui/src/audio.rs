//! 声音：symphonia 解 AAC，经环形缓冲交给 cpal 输出。
//!
//! 默认全走纯 Rust：自己解析 FLV 里的 AAC、拼 ADTS、解码、按时间戳排节拍。
//! `RS_AUDIO=ffmpeg` 退回老的 ffmpeg 管道，方便对照排障。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct Audio {
    ffmpeg: PathBuf,
    /// ffmpeg 回退时的子进程
    proc: Option<Child>,
    /// 纯 Rust 解码线程
    rust: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<f32>>>,
    volume: Arc<AtomicU32>,
    _stream: Option<cpal::Stream>,
    rate: u32,
    channels: u16,
}

impl Audio {
    /// 打开默认输出设备。没有设备或格式不支持就返回 None，播放器继续无声工作。
    pub fn new(ffmpeg: PathBuf) -> Option<Self> {
        let host = cpal::default_host();
        let device = host.default_output_device()?;
        let supported = device.default_output_config().ok()?;
        let rate = supported.sample_rate();
        let channels = supported.channels();
        let queue = Arc::new(Mutex::new(VecDeque::<f32>::new()));
        let volume = Arc::new(AtomicU32::new(1.0f32.to_bits()));

        let q = queue.clone();
        let v = volume.clone();
        let err_fn = |e| eprintln!("音频输出错误：{e}");
        let cfg = supported.config();
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => device
                .build_output_stream(
                    cfg.clone(),
                    move |d: &mut [f32], _| fill(d, &q, &v),
                    err_fn,
                    None,
                )
                .ok(),
            cpal::SampleFormat::I16 => device
                .build_output_stream(
                    cfg.clone(),
                    move |d: &mut [i16], _| fill(d, &q, &v),
                    err_fn,
                    None,
                )
                .ok(),
            cpal::SampleFormat::U16 => device
                .build_output_stream(
                    cfg.clone(),
                    move |d: &mut [u16], _| fill(d, &q, &v),
                    err_fn,
                    None,
                )
                .ok(),
            other => {
                eprintln!("音频设备采样格式不支持：{other:?}");
                None
            }
        }?;
        stream.play().ok()?;

        Some(Self {
            ffmpeg,
            proc: None,
            rust: None,
            stop: Arc::new(AtomicBool::new(false)),
            queue,
            volume,
            _stream: Some(stream),
            rate,
            channels,
        })
    }

    pub fn play(&mut self, file: &Path, offset: f64) {
        self.stop();
        let use_rust = std::env::var("RS_AUDIO")
            .map(|v| v != "ffmpeg")
            .unwrap_or(true);
        if use_rust && self.play_rust(file, offset) {
            return;
        }
        self.play_ffmpeg(file, offset);
    }

    /// 纯 Rust 起播。返回 false 表示调用方应该退回 ffmpeg。
    /// 只有「非 AAC 音轨」和「打开出错」才退回；纯视频文件直接静音，不白起进程。
    fn play_rust(&mut self, file: &Path, offset: f64) -> bool {
        let mut st = match crate::media::open_audio(file) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("音轨打不开（{e}），退回 ffmpeg");
                return false;
            }
        };
        let mut first = Vec::new();
        if let Err(e) = st.poll(&mut first, offset) {
            eprintln!("扫音轨失败（{e}），退回 ffmpeg");
            return false;
        }
        if let Some(name) = st.other() {
            eprintln!("音轨是 {name}，纯 Rust 只解 AAC，这一条交给 ffmpeg 兜底");
            return false;
        }
        if !st.saw_audio() {
            // 纯视频：静音播放，别为了没有的声音白起一个 ffmpeg
            return true;
        }
        let q = Arc::clone(&self.queue);
        let stop = Arc::clone(&self.stop);
        let (rate, channels) = (self.rate, self.channels);
        self.rust = Some(std::thread::spawn(move || {
            decode_loop_grow(st, first, offset, rate, channels, q, stop);
        }));
        true
    }

    fn play_ffmpeg(&mut self, file: &Path, offset: f64) {
        let mut cmd = Command::new(&self.ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-re"]);
        if offset > 0.5 {
            cmd.args(["-ss", &format!("{offset:.2}")]);
        }
        cmd.arg("-i")
            .arg(file)
            .args([
                "-vn",
                "-sn",
                "-ac",
                &self.channels.to_string(),
                "-ar",
                &self.rate.to_string(),
                "-f",
                "s16le",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let Ok(mut child) = cmd.spawn() else {
            eprintln!(
                "起不了 ffmpeg（{}），这条音轨只能静音",
                self.ffmpeg.display()
            );
            return;
        };
        if let Some(mut out) = child.stdout.take() {
            let q = self.queue.clone();
            // 缓冲上限半秒：积压再多就是解码超前或设备卡顿，丢旧的保住低延迟
            let cap = (self.rate as usize) * (self.channels as usize) / 2;
            std::thread::spawn(move || {
                use std::io::Read;
                let mut buf = vec![0u8; 16384];
                loop {
                    match out.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut q = q.lock().unwrap();
                            for c in buf[..n].chunks_exact(2) {
                                q.push_back(i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0);
                            }
                            while q.len() > cap {
                                q.pop_front();
                            }
                        }
                    }
                }
            });
        }
        self.proc = Some(child);
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.rust.take() {
            let _ = h.join();
        }
        if let Some(mut c) = self.proc.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Ok(mut q) = self.queue.lock() {
            q.clear();
        }
        // 复位，下一次 play 还能用同一个停止标志
        self.stop.store(false, Ordering::Relaxed);
    }

    pub fn set_volume(&self, v: f32) {
        self.volume
            .store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 可以一边写一边读的字节流：读到末尾就阻塞，等录制线程补数据
struct GrowSrc {
    data: Arc<Mutex<Vec<u8>>>,
    pos: usize,
    fed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl std::io::Read for GrowSrc {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            {
                let d = self.data.lock().unwrap();
                if self.pos < d.len() && !buf.is_empty() {
                    let n = (d.len() - self.pos).min(buf.len());
                    buf[..n].copy_from_slice(&d[self.pos..self.pos + n]);
                    self.pos += n;
                    return Ok(n);
                }
                if self.fed.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
                    return Ok(0);
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

impl std::io::Seek for GrowSrc {
    fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "边录边播的流不支持 seek",
        ))
    }
}

impl symphonia::core::io::MediaSource for GrowSrc {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// 纯 Rust 解码线程：symphonia 解 AAC，边解边等新录进来的帧，
/// 按已解出的帧数打节拍灌进环形缓冲。
fn decode_loop_grow(
    mut st: Box<dyn crate::media::AudioSrc>,
    first: Vec<u8>,
    offset: f64,
    dev_rate: u32,
    dev_ch: u16,
    queue: Arc<Mutex<VecDeque<f32>>>,
    stop: Arc<AtomicBool>,
) {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let src_ch = st.channels().max(1) as usize;
    let src_rate = st.rate().max(1);
    let frame_dur = 1024.0 / src_rate as f64;

    let data = Arc::new(Mutex::new(first));
    let fed = Arc::new(AtomicBool::new(false));

    // 录制侧：不停把文件里新写完的 AAC 帧追加进缓冲
    let filler = {
        let data = Arc::clone(&data);
        let fed = Arc::clone(&fed);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let mut add = Vec::new();
                if st.poll(&mut add, offset).is_err() {
                    break;
                }
                if !add.is_empty() {
                    if let Ok(mut d) = data.lock() {
                        d.extend_from_slice(&add);
                    }
                }
                if st.idle() >= Duration::from_secs(10) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            fed.store(true, Ordering::Relaxed);
        })
    };

    let src = GrowSrc {
        data,
        pos: 0,
        fed,
        stop: Arc::clone(&stop),
    };
    let mss = MediaSourceStream::new(Box::new(src), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("aac");
    let Ok(probed) = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) else {
        let _ = filler.join();
        return;
    };
    let mut reader = probed.format;
    let (track_id, params) = match reader.default_track() {
        Some(t) => (t.id, t.codec_params.clone()),
        None => {
            let _ = filler.join();
            return;
        }
    };
    let Ok(mut decoder) =
        symphonia::default::get_codecs().make(&params, &DecoderOptions::default())
    else {
        let _ = filler.join();
        return;
    };

    let cap = (dev_rate as usize) * (dev_ch as usize) / 2; // 半秒
    let mut out: Vec<f32> = Vec::with_capacity(4096);
    let mut frame_idx = 0usize;
    let t0 = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let packet = match reader.next_packet() {
            Ok(p) => p,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let idx = frame_idx;
        frame_idx += 1;
        let Ok(decoded) = decoder.decode(&packet) else {
            eprintln!("[audio] 第 {idx} 帧解不开，后面直接放弃（会静音）");
            break;
        };
        let spec = *decoded.spec();
        let mut sbuf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        sbuf.copy_interleaved_ref(decoded);
        let src = sbuf.samples();
        if src.is_empty() {
            continue;
        }
        out.clear();
        to_device_layout(src, src_ch, spec.rate, dev_ch as usize, dev_rate, &mut out);

        // 节拍：按已经解出的帧数算时刻，超前就等
        let target = Duration::from_secs_f64(idx as f64 * frame_dur);
        if let Some(rest) = target.checked_sub(t0.elapsed()) {
            if rest > Duration::from_millis(3) {
                std::thread::sleep(rest - Duration::from_millis(2));
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Ok(mut q) = queue.lock() {
            q.extend(out.iter().copied());
            while q.len() > cap {
                q.pop_front();
            }
        }
    }
    let _ = filler.join();
}

/// 把源 PCM 变成设备要的声道数/采样率。采样率不同时做帧内线性插值（够用）。
fn to_device_layout(
    src: &[f32],
    src_ch: usize,
    src_rate: u32,
    dev_ch: usize,
    dev_rate: u32,
    out: &mut Vec<f32>,
) {
    let frames = src.len() / src_ch;
    let ratio = src_rate as f64 / dev_rate as f64;
    let out_frames = if (ratio - 1.0).abs() < 1e-9 {
        frames
    } else {
        (frames as f64 / ratio) as usize
    };
    out.reserve(out_frames * dev_ch);
    let sample = |frame: usize, ch: usize| -> f32 {
        if src_ch == dev_ch {
            src[frame * src_ch + ch]
        } else if src_ch == 1 {
            src[frame]
        } else if dev_ch == 1 {
            // 多声道混成单声道：取前两路的平均，够用且不会削波
            let a = src[frame * src_ch];
            let b = src[frame * src_ch + 1.min(src_ch - 1)];
            (a + b) * 0.5
        } else {
            src[frame * src_ch + ch.min(src_ch - 1)]
        }
    };
    for k in 0..out_frames {
        let pos = k as f64 * ratio;
        let i0 = pos as usize;
        let frac = (pos - i0 as f64) as f32;
        let i1 = (i0 + 1).min(frames.saturating_sub(1));
        for ch in 0..dev_ch {
            let a = sample(i0.min(frames - 1), ch);
            let b = sample(i1, ch);
            out.push(a + (b - a) * frac);
        }
    }
}

/// 从环形缓冲取样本填满设备的这一块；取空了就补静音，不堵回调。
fn fill<T>(data: &mut [T], q: &Mutex<VecDeque<f32>>, vol: &AtomicU32)
where
    T: cpal::Sample + cpal::FromSample<f32>,
{
    let gain = f32::from_bits(vol.load(Ordering::Relaxed));
    let Ok(mut q) = q.lock() else {
        for s in data.iter_mut() {
            *s = T::from_sample(0.0f32);
        }
        return;
    };
    for s in data.iter_mut() {
        *s = T::from_sample(q.pop_front().unwrap_or(0.0) * gain);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_stereo_to_stereo_is_identity() {
        let src = [0.1f32, 0.2, 0.3, 0.4];
        let mut out = Vec::new();
        to_device_layout(&src, 2, 48000, 2, 48000, &mut out);
        assert_eq!(out, src);
    }

    #[test]
    fn layout_mono_duplicates_to_stereo() {
        let src = [0.5f32, -0.5];
        let mut out = Vec::new();
        to_device_layout(&src, 1, 48000, 2, 48000, &mut out);
        assert_eq!(out, vec![0.5, 0.5, -0.5, -0.5]);
    }

    #[test]
    fn layout_resamples_44100_to_48000() {
        let src = vec![0.0f32; 441 * 2];
        let mut out = Vec::new();
        to_device_layout(&src, 2, 44100, 2, 48000, &mut out);
        // 44100Hz 的 10ms 应该变成 48000Hz 的 10ms
        assert_eq!(out.len() / 2, 480);
    }

    /// 核心验收：自己拼的 ADTS 能被 symphonia 认出来并解出非静音 PCM。
    /// 不看时间戳、不等节拍，纯解码能力。
    #[test]
    fn adts_probes_and_decodes_to_pcm() {
        use symphonia::core::audio::SampleBuffer;
        use symphonia::core::codecs::DecoderOptions;
        use symphonia::core::formats::FormatOptions;
        use symphonia::core::io::MediaSourceStream;
        use symphonia::core::meta::MetadataOptions;
        use symphonia::core::probe::Hint;

        let clip = std::env::var("RS_TEST_CLIP")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(r"D:\temp\rstest\avc.flv"));
        if !clip.is_file() {
            eprintln!("没有样片，跳过");
            return;
        }
        let track = crate::media::load_audio(&clip).expect("解析 FLV 音轨失败");
        assert!(track.rate >= 8000, "采样率不合理：{}", track.rate);
        assert!(
            track.stamps.len() > 100,
            "音频帧太少：{}",
            track.stamps.len()
        );
        assert!(
            track.stamps.windows(2).all(|w| w[1] >= w[0]),
            "时间戳不是单调的"
        );

        let mss = MediaSourceStream::new(
            Box::new(std::io::Cursor::new(track.adts)),
            Default::default(),
        );
        let mut hint = Hint::new();
        hint.with_extension("aac");
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .expect("symphonia 认不出拼出来的 ADTS");
        let mut reader = probed.format;
        let (id, params) = {
            let t = reader.default_track().expect("没有音轨");
            (t.id, t.codec_params.clone())
        };
        let mut dec = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .expect("建 AAC 解码器失败");
        let (mut frames, mut non_silent, mut samples) = (0usize, false, 0usize);
        while let Ok(p) = reader.next_packet() {
            if p.track_id() != id {
                continue;
            }
            let d = dec.decode(&p).expect("AAC 解码失败");
            let mut sb = SampleBuffer::<f32>::new(d.capacity() as u64, *d.spec());
            sb.copy_interleaved_ref(d);
            samples += sb.samples().len();
            if sb.samples().iter().any(|s| s.abs() > 0.001) {
                non_silent = true;
            }
            frames += 1;
            if frames >= 20 {
                break;
            }
        }
        println!(
            "前 {frames} 帧解出 {samples} 个 f32 样本，非静音={non_silent}，源 {}Hz/{}声道",
            track.rate, track.channels
        );
        assert!(frames >= 20, "只解出 {frames} 帧");
        assert!(non_silent, "解出来全是静音，ADTS 头大概率拼错了");
    }

    /// 边录边播：文件只写了一半时先扫出一段，追加之后再扫出新的，拼起来还能解。
    #[test]
    fn audio_stream_follows_growth() {
        let src = PathBuf::from(r"D:\temp\rstest\small6s.flv");
        if !src.is_file() {
            eprintln!("没有增长测试素材，跳过");
            return;
        }
        let full = std::fs::read(&src).unwrap();
        let cut = full.len() * 2 / 5;
        let tmp = std::env::temp_dir().join(format!("rs_agrow_{}.flv", std::process::id()));
        std::fs::write(&tmp, &full[..cut]).unwrap();

        let mut st = match crate::media::AudioStream::open(&tmp) {
            Ok(s) => s,
            Err(e) => panic!("打开失败：{e}"),
        };
        let mut a1 = Vec::new();
        let n1 = st.poll(&mut a1, 0.0).expect("首轮扫音频失败");
        assert!(st.saw_audio, "没认出音轨");
        assert!(st.other.is_none(), "不该有非 AAC 音轨");
        assert!(n1 > 10, "只扫到 {n1} 帧音频");
        assert_eq!(st.rate, 48000, "采样率不对：{}", st.rate);
        assert_eq!(st.channels, 2, "声道数不对：{}", st.channels);

        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(&full[cut..]).unwrap();
        }
        let mut a2 = Vec::new();
        let n2 = st.poll(&mut a2, 0.0).expect("补数据后扫音频失败");
        let _ = std::fs::remove_file(&tmp);
        assert!(n2 > 0, "文件变长后没扫出新音频帧");

        // 两段拼起来丢给 symphonia，必须还能解出非静音
        let mut all = a1;
        all.extend_from_slice(&a2);
        use symphonia::core::audio::SampleBuffer;
        use symphonia::core::codecs::DecoderOptions;
        use symphonia::core::formats::FormatOptions;
        use symphonia::core::io::MediaSourceStream;
        use symphonia::core::meta::MetadataOptions;
        use symphonia::core::probe::Hint;
        let mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(all)), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("aac");
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .expect("增量拼出来的 ADTS 认不出");
        let mut reader = probed.format;
        let (id, params) = {
            let t = reader.default_track().expect("没有音轨");
            (t.id, t.codec_params.clone())
        };
        let mut dec = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .expect("建 AAC 解码器失败");
        let mut frames = 0usize;
        let mut non_silent = false;
        while let Ok(p) = reader.next_packet() {
            if p.track_id() != id {
                continue;
            }
            let d = dec.decode(&p).expect("AAC 解码失败");
            let mut sb = SampleBuffer::<f32>::new(d.capacity() as u64, *d.spec());
            sb.copy_interleaved_ref(d);
            if sb.samples().iter().any(|s| s.abs() > 0.001) {
                non_silent = true;
            }
            frames += 1;
            if frames >= 20 {
                break;
            }
        }
        assert!(frames >= 20, "增量拼出来的只解出 {frames} 帧");
        assert!(non_silent, "解出来全是静音");
    }

    /// 真实声卡 + 真实录播：验证「解出声音并灌进缓冲」。
    /// 没声卡的机器上直接跳过（CI 是无声卡的）。
    #[test]
    #[ignore = "需要真实声卡 + RS_TEST_CLIP 指向带 AAC 的录播"]
    fn audio_pipeline_gets_samples() {
        let clip = std::env::var("RS_TEST_CLIP")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(r"D:\temp\rstest\avc.flv"));
        if !clip.is_file() {
            eprintln!("没有样片，跳过");
            return;
        }
        let mut a = match Audio::new(PathBuf::from("ffmpeg")) {
            Some(a) => a,
            None => {
                eprintln!("没有输出设备，跳过");
                return;
            }
        };
        if let Some(s) = &a._stream {
            let _ = s.pause();
        }
        a.play(&clip, 0.0);
        std::thread::sleep(Duration::from_millis(1500));
        let (n, nonzero) = {
            let q = a.queue.lock().unwrap();
            (q.len(), q.iter().any(|s| s.abs() > 0.001))
        };
        let cap = (a.rate as usize) * (a.channels as usize) / 2;
        println!(
            "1.5 秒后缓冲样本数={n}（上限 {cap}）非静音={nonzero} 采样率={} 声道={}",
            a.rate, a.channels
        );
        a.stop();
        assert!(n >= cap / 2, "缓冲区样本太少：{n}，上限 {cap}");
        assert!(nonzero, "解出来的全是静音");
    }
}
