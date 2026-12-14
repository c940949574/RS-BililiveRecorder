//! fMP4（HLS 录制产物）链路测试：AV1 的录播是 mp4，不是 FLV。
//!
//! 素材取 `RS_MP4_CLIP`，默认 `D:\temp\rstest\av1_live.mp4`（真实 B 站 AV1 档录制，
//! av1 1920x1080@30 + aac）。文件不在就跳过。

#![allow(dead_code, unused_imports)] // 这些文件用 #[path] 把 src 整个编进来，未用到的分支不算问题
#[path = "../src/media/mod.rs"]
mod media;

use std::path::PathBuf;
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

fn clip() -> Option<PathBuf> {
    let p = std::env::var("RS_MP4_CLIP").unwrap_or_else(|_| r"D:\temp\rstest\av1_live.mp4".into());
    let path = PathBuf::from(p);
    if path.is_file() { Some(path) } else { None }
}

#[test]
fn parses_fmp4_frames_counts_and_size() {
    let Some(path) = clip() else {
        eprintln!("没有 mp4 样片，跳过");
        return;
    };
    let mut st = media::MediaMp4Stream::open(&path).expect("打不开 fMP4");
    st.poll().expect("扫 box 失败");
    eprintln!(
        "帧数 {} / 编码 {:?} / fps {:.2} / 时长 {:.2}s / 音频 {:?}",
        st.frames.len(),
        st.codec,
        st.fps(),
        st.duration(),
        st.audio
            .as_ref()
            .map(|a| (a.scale, a.asc.len(), a.samples.len()))
    );
    assert_eq!(st.codec, Some(media::MediaCodec::Av1), "编码判定错了");
    assert!(st.frames.len() > 200, "帧太少：{}", st.frames.len());
    assert!(st.frames.iter().any(|f| f.key), "一个关键帧都没有");
    assert!(
        st.fps() > 20.0 && st.fps() < 70.0,
        "帧率不合理：{}",
        st.fps()
    );
    // 帧偏移必须严格递增，且都在文件里
    let len = std::fs::metadata(&path).unwrap().len();
    let mut last = 0u64;
    for f in &st.frames {
        assert!(f.off >= last, "偏移没递增");
        assert!(f.off + f.len as u64 <= len, "帧越界");
        last = f.off;
    }
    let audio = st.audio.as_ref().expect("没找到音频轨");
    assert!(!audio.asc.is_empty(), "音频 ASC 没取到");
    assert!(audio.samples.len() > 20, "音频帧太少");

    let (w, h) = st.probe_size().expect("解不出宽高");
    eprintln!("解出宽高 {w}x{h}");
    assert!(w >= 640 && h >= 360, "宽高不对：{w}x{h}");
}

#[test]
fn plays_av1_fmp4_into_rgba() {
    let Some(path) = clip() else {
        eprintln!("没有 mp4 样片，跳过");
        return;
    };
    let (tx, rx) = sync_channel(8);
    let mut pb = media::MediaPlayback::start(path, 0.0, Some(720), tx).expect("AV1 起播失败");
    eprintln!("起播 {}x{} @ {:.2}", pb.width, pb.height, pb.fps);
    assert_eq!(pb.width, 1280);
    assert_eq!(pb.height, 720);
    let mut got = 0;
    let t = Instant::now();
    let want = pb.width * pb.height * 4;
    while got < 20 && t.elapsed() < Duration::from_secs(20) {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(f) => {
                assert_eq!(f.len(), want, "RGBA 大小不对");
                assert_eq!(f[3], 255, "alpha 不是不透明");
                got += 1;
            }
            Err(_) => break,
        }
    }
    pb.stop();
    assert!(got >= 20, "只收到 {got} 帧");
}

#[test]
fn mp4_audio_turns_into_decodable_adts() {
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let Some(path) = clip() else {
        eprintln!("没有 mp4 样片，跳过");
        return;
    };
    let mut st = media::MediaMp4AudioStream::open(&path).expect("打开 mp4 音轨失败");
    assert_eq!(st.other(), None, "应该认出是 AAC");
    assert!(st.saw_audio(), "没看到音轨");
    let mut adts = Vec::new();
    let mut frames = 0usize;
    for _ in 0..5 {
        frames += st.poll(&mut adts, 0.0).expect("扫音轨失败");
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!(
        "音频 {} 帧 / {} 字节 / {}Hz {}ch",
        frames,
        adts.len(),
        st.rate(),
        st.channels()
    );
    assert!(frames > 100, "音频帧太少：{frames}");
    assert_eq!(adts[0], 0xFF);
    assert_eq!(adts[1] & 0xF0, 0xF0, "ADTS syncword 不对");
    assert_eq!(st.rate(), 48000);
    assert_eq!(st.channels(), 2);

    // 交给 symphonia：能解出样本才算真的通
    let src = std::io::Cursor::new(adts);
    let mss = MediaSourceStream::new(Box::new(src), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("aac");
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .expect("symphonia 认不出这段 ADTS");
    let mut reader = probed.format;
    let track = reader.default_track().expect("没有音轨").id;
    let params = reader.default_track().unwrap().codec_params.clone();
    let mut dec = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .expect("建不出 AAC 解码器");
    let mut samples = 0usize;
    for _ in 0..50 {
        let Ok(packet) = reader.next_packet() else {
            break;
        };
        if packet.track_id() != track {
            continue;
        }
        if let Ok(buf) = dec.decode(&packet) {
            samples += buf.frames();
        }
    }
    eprintln!("symphonia 解出 {samples} 个采样点");
    assert!(samples > 5000, "只解出 {samples} 个采样点");
}

#[test]
fn seek_lands_on_requested_time_not_keyframe() {
    let Some(path) = clip() else {
        eprintln!("没有 mp4 样片，跳过");
        return;
    };
    // AV1 的 GOP 有好几秒，直接停在"目标前一个关键帧"会让拖到 10 秒变成 6 秒。
    // 正确行为：从关键帧开始解码、把中间帧只解不显示，出画点必须就是 10 秒。
    let (tx, rx) = sync_channel(8);
    let mut pb = media::MediaPlayback::start(path, 10.0, Some(360), tx).expect("seek 起播失败");
    assert!(
        (pb.start - 10.0).abs() < 0.05,
        "落点是 {} 秒，不是请求的 10 秒",
        pb.start
    );
    // 并且真的能出画
    let got = rx.recv_timeout(Duration::from_secs(5)).is_ok();
    pb.stop();
    assert!(got, "seek 之后没有画面");
}

#[test]
fn mp4_keeps_playing_while_file_grows() {
    let Some(path) = clip() else {
        eprintln!("没有 mp4 样片，跳过");
        return;
    };
    // 造一个"正在录"的文件：先只放前 40%，起播，播一会儿再把剩下的追加进去
    let tmp = std::env::temp_dir().join("rs_mp4_grow.mp4");
    let all = std::fs::read(&path).unwrap();
    let cut = all.len() * 2 / 5;
    std::fs::write(&tmp, &all[..cut]).unwrap();

    let (tx, rx) = sync_channel(32);
    let mut pb = media::MediaPlayback::start(tmp.clone(), 0.0, Some(360), tx).expect("起播失败");
    let mut got = 0;
    let t = Instant::now();
    while got < 10 && t.elapsed() < Duration::from_secs(15) {
        if rx.recv_timeout(Duration::from_secs(4)).is_err() {
            break;
        }
        got += 1;
    }
    eprintln!("追加前收到 {got} 帧");
    assert!(got >= 10, "追加前只有 {got} 帧");

    // 边写边播：用 append 打开，模拟录制进程继续落盘
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        f.write_all(&all[cut..]).unwrap();
        f.flush().unwrap();
    }
    let mut more = 0;
    let t = Instant::now();
    while more < 10 && t.elapsed() < Duration::from_secs(15) {
        if rx.recv_timeout(Duration::from_secs(4)).is_err() {
            break;
        }
        more += 1;
    }
    pb.stop();
    let _ = std::fs::remove_file(&tmp);
    eprintln!("追加后新增 {more} 帧，总时长 {:.2}s", pb.duration);
    assert!(more >= 10, "追加后只多出 {more} 帧");
}
