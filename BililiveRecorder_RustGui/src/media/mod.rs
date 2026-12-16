//! 纯 Rust 播放媒体层：解析 FLV、驱动三种解码器、把画面转成 RGBA。
//!
//! 这一层不碰界面，也不起子进程。播放器线程按时间戳把帧喂进来，拿到的是可以直接
//! 上传纹理的 RGBA 缓冲。
//!
//! 两种 FLV 视频 tag 都要认：
//!   - 老式：`byte0 = frameType<<4 | codecId`，`byte1 = 包类型`
//!   - 增强式（B 站的 HEVC / AV1 用它）：`byte0` 最高位为 1，低 4 位是包类型，
//!     紧跟着 4 字节 FourCC（`hvc1` / `av01` / `avc1`）

use std::ops::Range;

/// 支持的编码
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCodec {
    Avc,
    Hevc,
    Av1,
}

/// 一帧在码流里的位置与显示时间
#[allow(dead_code)] // 只在测试与 examples 里构造，bin 里走流式解析不用它
#[derive(Debug, Clone)]
pub struct MediaFrameRef {
    /// 显示时间（秒），取自 FLV tag 的时间戳
    pub pts: f64,
    /// 在 `MediaFlvFile::data` 里的字节区间
    pub range: Range<usize>,
    /// 是不是关键帧（帧内编码），seek 只能落在这里
    pub key: bool,
}

mod audio;
mod convert;
mod decode;
mod flv;
mod mp4;
mod playback;

#[cfg(windows)]
mod gpu;
#[cfg(windows)]
mod gpu_play;
#[cfg(windows)]
mod interop;

pub use audio::*;
pub use convert::*;
pub use decode::*;
pub use flv::*;
pub use mp4::*;
pub use playback::*;

#[cfg(windows)]
pub use gpu::*;
#[cfg(windows)]
pub use gpu_play::*;
#[cfg(windows)]
pub use interop::*;

/// 往容量有限的转发通道里塞一个值，等待期间反复看停止标志。
/// 不能直接 `send`：队列满时它会一直阻塞，而叫停的 UI 线程正阻塞在 `join` 里等这条线程退出，
/// 没人再去取队列里的东西 —— 关窗 / 暂停就冻死了。返回 false 表示别等了（被叫停或对端已走）。
pub(crate) fn send_or_stop<T>(
    tx: &std::sync::mpsc::SyncSender<T>,
    mut v: T,
    stop: &std::sync::atomic::AtomicBool,
) -> bool {
    loop {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        match tx.try_send(v) {
            Ok(()) => return true,
            Err(std::sync::mpsc::TrySendError::Full(back)) => {
                v = back;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_black_and_white() {
        // 有限范围：Y=16 是黑，Y=235 是白
        let black = MediaYuv {
            y: vec![16; 4],
            u: vec![128; 1],
            v: vec![128; 1],
            w: 2,
            h: 2,
        };
        let mut out = vec![0u8; 2 * 2 * 4];
        to_rgba(&black, &mut out);
        assert!(
            out[..3].iter().all(|&b| b == 0),
            "黑应该是 0,0,0，实际 {:?}",
            &out[..4]
        );

        let white = MediaYuv {
            y: vec![235; 4],
            u: vec![128; 1],
            v: vec![128; 1],
            w: 2,
            h: 2,
        };
        to_rgba(&white, &mut out);
        assert!(
            out[..3].iter().all(|&b| b >= 250),
            "白应该接近 255，实际 {:?}",
            &out[..4]
        );
    }

    #[test]
    fn rgba_alpha_is_opaque() {
        let f = MediaYuv {
            y: vec![128; 1],
            u: vec![128; 1],
            v: vec![128; 1],
            w: 1,
            h: 1,
        };
        let mut out = vec![0u8; 4];
        to_rgba(&f, &mut out);
        assert_eq!(out[3], 255);
    }

    #[test]
    fn scaled_output_keeps_size_and_alpha() {
        // 4x4 纯黑缩到 2x2：尺寸对、还是黑的、alpha 还得是 255
        let f = MediaYuv {
            y: vec![16; 16],
            u: vec![128; 4],
            v: vec![128; 4],
            w: 4,
            h: 4,
        };
        let mut out = vec![0u8; 2 * 2 * 4];
        to_rgba_scaled(&f, &mut out, 2, 2);
        assert_eq!(out.len(), 16);
        assert!(
            out.as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0 && p[3] == 255)
        );
    }

    #[test]
    fn scaled_size_keeps_aspect_and_even() {
        assert_eq!(scaled_size(1920, 1080, None), (1920, 1080));
        assert_eq!(scaled_size(1920, 1080, Some(720)), (1280, 720));
        assert_eq!(scaled_size(1920, 1080, Some(360)), (640, 360));
        // 目标比源还大时不动
        assert_eq!(scaled_size(1280, 720, Some(1080)), (1280, 720));
    }

    /// 造一个最小 FLV：13 字节头 + 若干 tag，用来测"认格式"这类逻辑
    fn tiny_flv(tags: &[(u8, &[u8])]) -> Vec<u8> {
        let mut v = vec![b'F', b'L', b'V', 1, 0, 0, 0, 0, 9, 0, 0, 0, 0];
        for (t, body) in tags {
            let n = body.len();
            v.push(*t);
            v.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]);
            v.extend_from_slice(&[0, 0, 0, 0]); // 时间戳 + 扩展
            v.extend_from_slice(&[0, 0, 0]); // stream id
            v.extend_from_slice(body);
            v.extend_from_slice(&[0, 0, 0, 0]); // previous tag size
        }
        v
    }

    #[test]
    fn audio_reports_opus_to_the_ffmpeg_fallback() {
        // 0xDF = SoundFormat 13 (Opus) | 0x0F
        let flv = tiny_flv(&[(8, &[0xDF, 0x01, 0x02, 0x03, 0x04])]);
        let p = std::env::temp_dir().join("rs_audio_opus_probe.flv");
        std::fs::write(&p, &flv).unwrap();
        let r = load_audio(&p);
        let _ = std::fs::remove_file(&p);
        match r {
            Err(MediaAudioError::Unsupported(name)) => assert_eq!(name, "Opus"),
            _ => panic!("Opus 音轨没被认出来"),
        }
    }

    #[test]
    fn audio_reports_no_track_for_video_only() {
        let flv = tiny_flv(&[(9, &[0x17, 0x00, 0, 0, 0, 1])]);
        let p = std::env::temp_dir().join("rs_audio_none_probe.flv");
        std::fs::write(&p, &flv).unwrap();
        let r = load_audio(&p);
        let _ = std::fs::remove_file(&p);
        assert!(
            matches!(r, Err(MediaAudioError::NoTrack)),
            "纯视频文件应该报 NoTrack"
        );
    }

    #[test]
    fn audio_reports_enhanced_fourcc_to_the_ffmpeg_fallback() {
        // 增强式音频头：0xF0（Device-specific）+ FourCC "Opus"
        let flv = tiny_flv(&[(8, &[0xF0, b'O', b'p', b'u', b's', 0x01])]);
        let p = std::env::temp_dir().join("rs_audio_fourcc_probe.flv");
        std::fs::write(&p, &flv).unwrap();
        let r = load_audio(&p);
        let _ = std::fs::remove_file(&p);
        match r {
            Err(MediaAudioError::Unsupported(name)) => assert_eq!(name, "Opus"),
            _ => panic!("增强式 FourCC 音频没被认出来"),
        }
    }

    #[test]
    fn keyframe_search_picks_last_at_or_before() {
        let f = MediaFlvFile {
            codec: MediaCodec::Avc,
            data: Vec::new(),
            frames: vec![
                MediaFrameRef {
                    pts: 0.0,
                    range: 0..1,
                    key: true,
                },
                MediaFrameRef {
                    pts: 1.0,
                    range: 1..2,
                    key: false,
                },
                MediaFrameRef {
                    pts: 2.0,
                    range: 2..3,
                    key: true,
                },
                MediaFrameRef {
                    pts: 3.0,
                    range: 3..4,
                    key: false,
                },
            ],
            width: 2,
            height: 2,
            duration: 4.0,
            fps: 1.0,
        };
        assert_eq!(f.keyframe_at(0.0), 0);
        assert_eq!(f.keyframe_at(1.5), 0);
        assert_eq!(f.keyframe_at(2.0), 2);
        assert_eq!(f.keyframe_at(99.0), 2);
    }
}
