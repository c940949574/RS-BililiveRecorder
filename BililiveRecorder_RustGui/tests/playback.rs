//! 播放链路的端到端测试：从真实录播文件起播，收到的是能直接上纹理的 RGBA。
//!
//! 素材路径取 `RS_TEST_CLIP`，默认 `D:\temp\rstest\avc.flv`；文件不在就跳过，
//! 免得在没有样片的机器上红。

#![allow(dead_code, unused_imports)] // 这些文件用 #[path] 把 src 整个编进来，未用到的分支不算问题
#[path = "../src/media/mod.rs"]
mod media;

use std::collections::HashSet;
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

fn clip() -> Option<std::path::PathBuf> {
    let p = std::env::var("RS_TEST_CLIP").unwrap_or_else(|_| r"D:\temp\rstest\avc.flv".to_string());
    let path = std::path::PathBuf::from(p);
    if path.is_file() { Some(path) } else { None }
}

#[test]
fn plays_real_recording_and_yields_rgba() {
    let Some(path) = clip() else {
        eprintln!("没有样片，跳过");
        return;
    };
    let (tx, rx) = sync_channel(8);
    let mut pb = media::MediaPlayback::start(path, 0.0, None, tx).expect("起播失败");
    assert!(pb.width > 0 && pb.height > 0, "宽高没解出来");
    assert!(pb.fps > 10.0 && pb.fps < 200.0, "帧率不合理：{}", pb.fps);

    let (w, h) = (pb.width, pb.height);
    let mut got = 0usize;
    let mut first: Option<Vec<u8>> = None;
    let deadline = Instant::now() + Duration::from_secs(15);
    while got < 20 && Instant::now() < deadline {
        if let Ok(buf) = rx.recv_timeout(Duration::from_millis(500)) {
            assert_eq!(buf.len(), w * h * 4, "RGBA 帧大小不对");
            if first.is_none() {
                first = Some(buf);
            }
            got += 1;
        }
    }
    pb.stop();
    assert!(got >= 20, "15 秒内只收到 {got} 帧，链路没跑起来");

    // 画面不能是纯色：真画面几千个不同颜色，解错了往往是一片灰
    let f = first.unwrap();
    let distinct: HashSet<(u8, u8, u8)> = f
        .as_chunks::<4>()
        .0
        .iter()
        .take(200_000)
        .map(|p| (p[0], p[1], p[2]))
        .collect();
    assert!(
        distinct.len() > 200,
        "画面疑似纯色，只有 {} 种颜色",
        distinct.len()
    );
    assert!(
        f.as_chunks::<4>().0.iter().all(|p| p[3] == 255),
        "alpha 必须是 255"
    );
}

/// AV1 目前手上的真实样片只有 IVF，没有 B 站的 AV1-FLV，所以这里验解码环节。
#[test]
fn av1_decoder_works_on_ivf() {
    let path =
        std::path::Path::new(r"E:\AI-models\rs-biliRec-beta\测试素材\B站直播_AV1_1080p30_20秒.ivf");
    if !path.is_file() {
        eprintln!("没有 AV1 样片，跳过");
        return;
    }
    let buf = std::fs::read(path).unwrap();
    assert!(buf.len() > 1024 && &buf[..4] == b"DKIF");
    let mut dec = media::MediaDecoder::new(media::MediaCodec::Av1).expect("建 AV1 解码器失败");
    let mut pos = 32usize;
    let (mut frames, mut w, mut h) = (0usize, 0usize, 0usize);
    while pos + 12 <= buf.len() && frames < 60 {
        let size =
            u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 12;
        if pos + size > buf.len() {
            break;
        }
        let au = &buf[pos..pos + size];
        pos += size;
        if let Ok(v) = dec.push(au, frames as i64 * 33) {
            for f in &v {
                w = f.w;
                h = f.h;
            }
            frames += v.len();
        }
    }
    assert!(frames >= 30, "只解出 {frames} 帧");
    assert_eq!((w, h), (1920, 1080), "分辨率不对：{w}x{h}");
}

#[test]
fn start_with_720_outputs_720() {
    let Some(path) = clip() else {
        eprintln!("没有样片，跳过");
        return;
    };
    let (tx, rx) = sync_channel(4);
    let mut pb = media::MediaPlayback::start(path, 0.0, Some(720), tx).expect("起播失败");
    assert_eq!((pb.width, pb.height), (1280, 720), "720 档没缩对");
    let buf = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("10 秒没收到帧");
    assert_eq!(buf.len(), 1280 * 720 * 4, "帧大小没跟着档位走");
    pb.stop();
}

#[test]
fn seek_lands_on_keyframe_not_before() {
    let Some(path) = clip() else {
        eprintln!("没有样片，跳过");
        return;
    };
    let f = media::load(&path).expect("解析失败");
    assert!(f.frames.len() > 10);
    let key_positions: Vec<f64> = f.frames.iter().filter(|x| x.key).map(|x| x.pts).collect();
    assert!(!key_positions.is_empty(), "一个关键帧都没标出来");
    // 取第一个关键帧之后 1 秒的位置，必须落在某个关键帧上，且不晚于目标
    let target = key_positions[0] + 1.0;
    let i = f.keyframe_at(target);
    assert!(f.frames[i].key, "落点不是关键帧");
    assert!(f.frames[i].pts <= target, "落点比目标还晚");
}

/// 只解析完整的 tag：截断的文件先少几帧，补齐后追平，且和一次性解析的结果一致。
#[test]
fn stream_polls_only_complete_tags() {
    let Some(path) = clip() else {
        eprintln!("没有样片，跳过");
        return;
    };
    let full = std::fs::read(&path).unwrap();
    let cut = full.len() * 3 / 5;
    let tmp = std::env::temp_dir().join(format!("rs_part_{}.flv", std::process::id()));
    std::fs::write(&tmp, &full[..cut]).unwrap();

    let mut st = media::MediaFlvStream::open(&tmp).expect("打开失败");
    st.poll().expect("首轮解析失败");
    let partial = st.frames.len();
    assert!(partial > 10, "截断的一半里应该有帧，实际 {partial}");

    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        f.write_all(&full[cut..]).unwrap();
    }
    st.poll().expect("补数据后解析失败");
    let after = st.frames.len();
    let _ = std::fs::remove_file(&tmp);
    assert!(partial < after, "补齐后帧数应该变多：{partial} -> {after}");

    let whole = media::load(&path).expect("一次性解析失败");
    let diff = (after as i64 - whole.frames.len() as i64).abs();
    assert!(
        diff <= 2,
        "增量解析和一次性解析帧数不一致：{after} vs {}",
        whole.frames.len()
    );
}

/// 文件一边长一边播：起播只写了一半，补齐后播放器得继续出帧，而且不能自行判"播完"。
#[test]
fn keeps_playing_while_file_grows() {
    let src = std::env::var("RS_TEST_CLIP")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(r"D:\temp\rstest\clip720.flv"));
    let src = src.as_path();
    if !src.is_file() {
        eprintln!("没有增长测试素材，跳过");
        return;
    }
    let full = std::fs::read(src).unwrap();
    let cut = full.len() * 2 / 5;
    let tmp = std::env::temp_dir().join(format!("rs_grow_{}.flv", std::process::id()));
    std::fs::write(&tmp, &full[..cut]).unwrap();

    let (tx, rx) = sync_channel(8);
    let mut pb = media::MediaPlayback::start(tmp.clone(), 0.0, Some(360), tx).expect("起播失败");
    let mut got = 0usize;
    let t1 = Instant::now();
    while got < 20 && t1.elapsed() < Duration::from_secs(10) {
        if rx.recv_timeout(Duration::from_millis(300)).is_ok() {
            got += 1;
        }
    }
    assert!(got >= 20, "起播阶段只收到 {got} 帧");

    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        f.write_all(&full[cut..]).unwrap();
    }
    let before = got;
    let t2 = Instant::now();
    while got < before + 40 && t2.elapsed() < Duration::from_secs(10) {
        if rx.recv_timeout(Duration::from_millis(300)).is_ok() {
            got += 1;
        }
    }
    let still_playing = !pb.finished();
    pb.stop();
    let _ = std::fs::remove_file(&tmp);
    assert!(
        got >= before + 40,
        "文件变长后没有继续播：{before} -> {got}"
    );
    assert!(still_playing, "文件还在写，不该判定播完");
}

/// 1080p60 必须由纯 Rust 链路接住：转 RGBA 拆到独立线程后才敢接这个规格。
#[test]
fn accepts_1080p60() {
    let p = std::path::Path::new(r"D:\temp\rstest\avc.flv");
    if !p.is_file() {
        eprintln!("没有 1080p60 素材，跳过");
        return;
    }
    let (tx, rx) = sync_channel(8);
    let mut pb = match media::MediaPlayback::start(p.to_path_buf(), 0.0, Some(720), tx) {
        Ok(pb) => pb,
        Err(e) => panic!("1080p60 应该接住，实际拒绝：{e}"),
    };
    assert_eq!(
        (pb.width, pb.height),
        (1280, 720),
        "选了 720 档就得输出 720"
    );
    let t = Instant::now();
    let mut got = 0usize;
    while got < 20 && t.elapsed() < Duration::from_secs(10) {
        if rx.recv_timeout(Duration::from_millis(300)).is_ok() {
            got += 1;
        }
    }
    pb.stop();
    assert!(got >= 20, "1080p60 只出了 {got} 帧");
}
