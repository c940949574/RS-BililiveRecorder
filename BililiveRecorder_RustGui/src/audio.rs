//! 声音：ffmpeg 解出 PCM，经环形缓冲交给 cpal 输出。
//!
//! 和视频各走一条解码通路，都带 `-re`，靠输出的实时速率对齐，
//! 不做严格的音画时钟同步——差几十毫秒肉眼看不出。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct Audio {
    ffmpeg: PathBuf,
    proc: Option<Child>,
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
                .build_output_stream(cfg.clone(), move |d: &mut [f32], _| fill(d, &q, &v), err_fn, None)
                .ok(),
            cpal::SampleFormat::I16 => device
                .build_output_stream(cfg.clone(), move |d: &mut [i16], _| fill(d, &q, &v), err_fn, None)
                .ok(),
            cpal::SampleFormat::U16 => device
                .build_output_stream(cfg.clone(), move |d: &mut [u16], _| fill(d, &q, &v), err_fn, None)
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
            queue,
            volume,
            _stream: Some(stream),
            rate,
            channels,
        })
    }

    pub fn play(&mut self, file: &Path, offset: f64) {
        self.stop();
        let mut cmd = Command::new(&self.ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-re"]);
        if offset > 0.5 {
            cmd.args(["-ss", &format!("{offset:.2}")]);
        }
        cmd.arg("-i")
            .arg(file)
            .args([
                "-vn", "-sn",
                "-ac", &self.channels.to_string(),
                "-ar", &self.rate.to_string(),
                "-f", "s16le", "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let Ok(mut child) = cmd.spawn() else { return };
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
        if let Some(mut c) = self.proc.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Ok(mut q) = self.queue.lock() {
            q.clear();
        }
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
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

/// 从环形缓冲取样本填满设备的这一块；取空了就补静音，不堵回调。
fn fill<T>(data: &mut [T], q: &Mutex<VecDeque<f32>>, vol: &AtomicU32)
where
    T: cpal::Sample + cpal::FromSample<f32>,
{
    let gain = f32::from_bits(vol.load(Ordering::Relaxed));
    let Ok(mut q) = q.lock() else {
        for s in data.iter_mut() { *s = T::from_sample(0.0f32); }
        return;
    };
    for s in data.iter_mut() {
        *s = T::from_sample(q.pop_front().unwrap_or(0.0) * gain);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真实设备 + 真实文件，验证「解出声音并灌进缓冲」这条链路。
    /// 跑之前把输出流暂停，免得测试期间出声。
    #[test]
    #[ignore]
    fn audio_pipeline_gets_samples() {
        let ff = std::env::var("RS_TEST_FFMPEG").map(PathBuf::from).ok()
            .filter(|p| p.is_file()).expect("设置 RS_TEST_FFMPEG 指向 ffmpeg.exe");
        let clip = std::env::var("RS_TEST_CLIP_A").map(PathBuf::from).ok()
            .filter(|p| p.is_file()).expect("设置 RS_TEST_CLIP_A 指向一段真实 flv");

        let mut a = Audio::new(ff).expect("当前机器没有可用的输出设备");
        if let Some(s) = &a._stream {
            let _ = s.pause();
        }
        a.play(&clip, 0.0);
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let n = a.queue.lock().unwrap().len();
        let cap = (a.rate as usize) * (a.channels as usize) / 2;
        let nonzero = a.queue.lock().unwrap().iter().any(|s| s.abs() > 0.001);
        println!("1.5 秒后缓冲样本数={n}（上限 {cap}）非静音={nonzero} 采样率={} 声道={}", a.rate, a.channels);
        assert!(n >= cap / 2, "缓冲区样本太少：{n}，上限 {cap}");
        assert!(nonzero, "解出来的全是静音，检查 ffmpeg 的音频参数");
        a.stop();
    }
}
