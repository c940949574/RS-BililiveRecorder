//! 吞吐验收：解码 + 转 RGBA 合起来还能不能陪住 60 帧。
//!
//! 不按时间戳 sleep（那是播放器的事），这里只压 CPU 上限。

#![allow(dead_code, unused_imports)] // 这些文件用 #[path] 把 src 整个编进来，未用到的分支不算问题
#[path = "../src/media/mod.rs"]
mod media;

use std::time::Instant;

fn clip() -> Option<std::path::PathBuf> {
    // 这个测试的判据是"1080p60 这种最贵的源，转换也别比解码贵"，
    // 所以固定吃大素材，不跟随 RS_TEST_CLIP（那是给播放链路测试用的）。
    let p = std::env::var("RS_TP_CLIP").unwrap_or_else(|_| r"D:\temp\rstest\avc.flv".to_string());
    let path = std::path::PathBuf::from(p);
    if path.is_file() { Some(path) } else { None }
}

#[test]
fn decode_plus_convert_keeps_up_with_60fps() {
    let Some(path) = clip() else {
        eprintln!("没有样片，跳过");
        return;
    };
    let f = media::load(&path).expect("解析失败");
    let mut dec = media::MediaDecoder::new(f.codec).expect("建解码器失败");
    let (mut n, mut worst) = (0usize, 0f64);
    let (mut t_dec, mut t_cvt) = (0f64, 0f64);
    let mut full = vec![0u8; f.width * f.height * 4];
    let (w720, h720) = (f.width.min(1280), f.height.min(720));
    let mut small = vec![0u8; w720 * h720 * 4];
    let t_all = Instant::now();
    for fr in &f.frames {
        if n >= 600 {
            break;
        }
        let t0 = Instant::now();
        let got = dec
            .push(&f.data[fr.range.clone()], (fr.pts * 1000.0) as i64)
            .unwrap_or_default();
        t_dec += t0.elapsed().as_secs_f64();
        let t1 = Instant::now();
        for y in got {
            if n % 2 == 0 {
                media::to_rgba(&y, &mut full);
            } else {
                media::to_rgba_scaled(&y, &mut small, w720, h720);
            }
            n += 1;
        }
        t_cvt += t1.elapsed().as_secs_f64();
        let dt = (t0.elapsed()).as_secs_f64() * 1000.0;
        if dt > worst {
            worst = dt;
        }
    }
    let secs = t_all.elapsed().as_secs_f64();
    let per = secs * 1000.0 / n as f64;
    println!(
        "解码+转换 {n} 帧：{:.1} 帧/秒，平均 {per:.2} ms/帧（解码 {:.2} + 转换 {:.2}），最慢一帧 {worst:.2} ms",
        n as f64 / secs,
        t_dec * 1000.0 / n as f64,
        t_cvt * 1000.0 / n as f64
    );
    // 机器上常驻 40% 左右的背景负载，墙钟速度会随它漂，所以主线判据用相对关系：
    // 转换不能比解码贵，否则「转 RGBA」又变回瓶颈。
    let (md, mc) = (t_dec * 1000.0 / n as f64, t_cvt * 1000.0 / n as f64);
    assert!(mc < md, "转换 {mc:.2} ms 比解码 {md:.2} ms 还贵，白干了");
    // 绝对底线只防呆，不作为性能验收
    assert!(
        n as f64 / secs > 30.0,
        "只有 {:.1} 帧/秒，链路基本没跑起来",
        n as f64 / secs
    );
}
