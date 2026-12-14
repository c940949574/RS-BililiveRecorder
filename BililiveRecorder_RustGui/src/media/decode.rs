use super::*;

/// 一帧解码结果（平面 YUV 4:2:0，8 位）
pub struct MediaYuv {
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub w: usize,
    pub h: usize,
}
/// 三种解码器
pub enum MediaDecoder {
    Avc(rusty_h264::Decoder),
    Hevc(rusty_h265::Decoder),
    Av1(rusty_av1d::Decoder),
}
impl MediaDecoder {
    pub fn new(codec: MediaCodec) -> Result<Self, String> {
        Ok(match codec {
            MediaCodec::Avc => MediaDecoder::Avc(rusty_h264::Decoder::new()),
            MediaCodec::Hevc => MediaDecoder::Hevc(rusty_h265::Decoder::new()),
            MediaCodec::Av1 => {
                let mut s = rusty_av1d::Settings::new();
                s.set_n_threads(0);
                // 关键：默认的帧级并行会让解码器攒几帧再一起吐。实测 1080p60 是
                // "6 帧一批、每批 95ms"——平均 60 帧/秒，节奏却是一顿一顿的。
                // 压到 1 帧延迟后逐帧出图；解码单帧 3.8ms，帧预算 16.7ms，够用。
                s.set_max_frame_delay(1);
                MediaDecoder::Av1(
                    rusty_av1d::Decoder::with_settings(&s)
                        .map_err(|e| format!("建 AV1 解码器失败：{e:?}"))?,
                )
            }
        })
    }
    /// 送一个访问单元，返回这一次能取出的帧（0 或 1 帧）
    pub fn push(&mut self, au: &[u8], pts_ms: i64) -> Result<Vec<MediaYuv>, String> {
        let mut out = Vec::new();
        match self {
            MediaDecoder::Avc(d) => match d.decode(au) {
                Ok(Some(f)) => out.push(MediaYuv {
                    y: f.y,
                    u: f.u,
                    v: f.v,
                    w: f.width,
                    h: f.height,
                }),
                Ok(None) => {}
                Err(e) => return Err(format!("H.264 解码失败：{e:?}")),
            },
            MediaDecoder::Hevc(d) => {
                d.push_annexb(au, Some(pts_ms))
                    .map_err(|e| format!("H.265 送帧失败：{e:?}"))?;
                while let Ok(f) = d.next_frame() {
                    let mut buf = Vec::new();
                    f.write_yuv(&mut buf);
                    let (w, h) = (f.width, f.height);
                    let ys = w * h;
                    let cs = w.div_ceil(2) * h.div_ceil(2);
                    if buf.len() >= ys + cs * 2 {
                        out.push(MediaYuv {
                            y: buf[..ys].to_vec(),
                            u: buf[ys..ys + cs].to_vec(),
                            v: buf[ys + cs..ys + cs * 2].to_vec(),
                            w,
                            h,
                        });
                    }
                }
            }
            MediaDecoder::Av1(d) => {
                use rusty_av1d::Rav1dError;
                let mut pending = false;
                loop {
                    if pending {
                        match d.send_pending_data() {
                            // 续送完了：这一拍落到下面送新数据；pending 的下一拍
                            // 要么 break、要么重新置 true，这里改成 false 也读不到，
                            // 所以干脆不动它
                            Ok(()) => {}
                            Err(Rav1dError::TryAgain) => {
                                take_av1(d, &mut out);
                                continue;
                            }
                            Err(e) => return Err(format!("AV1 续送失败：{e:?}")),
                        }
                    }
                    match d.send_data(au.to_vec().into_boxed_slice(), None, None, None) {
                        Ok(()) => break,
                        Err(Rav1dError::TryAgain) => {
                            pending = true;
                            take_av1(d, &mut out);
                        }
                        Err(e) => return Err(format!("AV1 送帧失败：{e:?}")),
                    }
                }
                take_av1(d, &mut out);
            }
        }
        Ok(out)
    }
    /// 收尾：把解码器里压着的帧全吐出来
    pub fn flush(&mut self) -> Vec<MediaYuv> {
        let mut out = Vec::new();
        match self {
            MediaDecoder::Avc(_) => {}
            MediaDecoder::Hevc(d) => {
                d.flush();
                while let Ok(f) = d.next_frame() {
                    let mut buf = Vec::new();
                    f.write_yuv(&mut buf);
                    let (w, h) = (f.width, f.height);
                    let ys = w * h;
                    let cs = w.div_ceil(2) * h.div_ceil(2);
                    if buf.len() >= ys + cs * 2 {
                        out.push(MediaYuv {
                            y: buf[..ys].to_vec(),
                            u: buf[ys..ys + cs].to_vec(),
                            v: buf[ys + cs..ys + cs * 2].to_vec(),
                            w,
                            h,
                        });
                    }
                }
            }
            MediaDecoder::Av1(d) => {
                d.flush();
                take_av1(d, &mut out);
            }
        }
        out
    }
}
pub fn take_av1(d: &mut rusty_av1d::Decoder, out: &mut Vec<MediaYuv>) {
    use rusty_av1d::PlanarImageComponent as C;
    while let Ok(pic) = d.get_picture() {
        let (w, h) = (pic.width() as usize, pic.height() as usize);
        if pic.bit_depth() != 8 {
            continue;
        }
        // plane() 返回的是含行间填充的整块数据，要按 stride 逐行收紧
        let grab = |c: C, pw: usize, ph: usize| -> Vec<u8> {
            let src = pic.plane(c);
            let stride = pic.stride(c) as usize;
            let mut v = Vec::with_capacity(pw * ph);
            for row in 0..ph {
                let s = row * stride;
                let e = (s + pw).min(src.len());
                if s >= src.len() {
                    break;
                }
                v.extend_from_slice(&src[s..e]);
            }
            v.resize(pw * ph, 0);
            v
        };
        let y = grab(C::Y, w, h);
        let u = grab(C::U, w.div_ceil(2), h.div_ceil(2));
        let v = grab(C::V, w.div_ceil(2), h.div_ceil(2));
        out.push(MediaYuv { y, u, v, w, h });
    }
}
