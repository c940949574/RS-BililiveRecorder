//! 只用 gpu.rs 解码，不建窗口、不碰 GL。用来隔离“模块本身”和“环境”的问题。
//! 跑法：`cargo run --release --example mf_only`

#![allow(dead_code, unused_imports)] // 这些文件用 #[path] 把 src 整个编进来，未用到的分支不算问题
#[path = "../src/media/mod.rs"]
mod media;

use std::time::Instant;

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| r"D:\temp\rstest\avc.flv".to_string());
    let gpu = match media::create_device(0x10DE) {
        Some(g) => g,
        None => {
            println!("建设备失败");
            return;
        }
    };

    let (codec, seq, frames, w, h, fps) = if path.ends_with(".flv") {
        let f = match media::load(std::path::Path::new(&path)) {
            Ok(f) => f,
            Err(e) => {
                println!("读文件失败：{e}");
                return;
            }
        };
        let seq = f
            .frames
            .first()
            .map(|fr| f.data[..fr.range.start].to_vec())
            .filter(|v| !v.is_empty());
        let fr: Vec<Vec<u8>> = f
            .frames
            .iter()
            .map(|x| f.data[x.range.clone()].to_vec())
            .collect();
        (
            f.codec,
            seq,
            fr,
            f.width as u32,
            f.height as u32,
            f.fps.round().max(1.0) as u32,
        )
    } else {
        let mut s = match media::MediaMp4Stream::open(&path) {
            Ok(s) => s,
            Err(e) => {
                println!("读 mp4 失败：{e}");
                return;
            }
        };
        let n = s.frames.len();
        // mp4 要先把索引/数据扫完，frames 才会被填满
        loop {
            match s.poll() {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let n = s.frames.len().max(n);
        let mut fr = Vec::with_capacity(n);
        for i in 0..n {
            match s.read_frame(i) {
                Ok(b) => fr.push(b),
                Err(_) => break,
            }
        }
        let (w, h) = s.probe_size().unwrap_or((0, 0));
        (
            s.codec.unwrap_or(media::MediaCodec::Av1),
            None,
            fr,
            w as u32,
            h as u32,
            s.fps().round().max(1.0) as u32,
        )
    };

    println!("{path}  {w}x{h}@{fps}  {} 帧", frames.len());
    let mut dec =
        match media::MediaGpuDecoder::new(&gpu.dev, &gpu.ctx, codec, w, h, fps, seq.as_deref()) {
            Some(d) => d,
            None => {
                println!("解码器建不起来");
                return;
            }
        };
    let fdur = 10_000_000 / fps.max(1) as i64;
    let t0 = Instant::now();
    let mut n = 0usize;
    for i in 0..frames.len() {
        if let Some(_f) = dec.decode(&frames[i], i as i64 * fdur, fdur) {
            n += 1;
        }
    }
    let el = t0.elapsed().as_secs_f64();
    println!(
        "解出 {n} / {} 帧，{:.2}s，{:.1} 帧/秒",
        frames.len(),
        el,
        n as f64 / el.max(0.001)
    );
}
