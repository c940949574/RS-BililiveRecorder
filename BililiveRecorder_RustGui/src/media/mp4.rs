use super::*;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn be32(b: &[u8], i: usize) -> u32 {
    ((b[i] as u32) << 24) | ((b[i + 1] as u32) << 16) | ((b[i + 2] as u32) << 8) | b[i + 3] as u32
}
pub fn be64(b: &[u8], i: usize) -> u64 {
    ((be32(b, i) as u64) << 32) | be32(b, i + 4) as u64
}
/// 遍历一层 box，回调拿到类型和 body（已去掉 box 头）
pub fn walk_boxes<'a>(d: &'a [u8], mut f: impl FnMut(&'a [u8], &'a [u8])) {
    let mut i = 0usize;
    while i + 8 <= d.len() {
        let mut sz = be32(d, i) as usize;
        let ty = &d[i + 4..i + 8];
        let mut hdr = 8usize;
        if sz == 1 && i + 16 <= d.len() {
            sz = be64(d, i + 8) as usize;
            hdr = 16;
        } else if sz == 0 {
            sz = d.len() - i;
        }
        if sz < hdr || i + sz > d.len() {
            break;
        }
        f(ty, &d[i + hdr..i + sz]);
        i += sz;
    }
}
#[allow(dead_code)] // 通用盒子查找，测试里按名字取 box 用
pub fn find_box<'a>(d: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut hit = None;
    walk_boxes(d, |ty, body| {
        if hit.is_none() && ty == name {
            hit = Some(body);
        }
    });
    hit
}
/// esds 里的 AudioSpecificConfig（tag 0x05）：symphonia 解裸 AAC 要用它拼 ADTS
pub fn find_asc(esds: &[u8]) -> Option<Vec<u8>> {
    let mut i = 0usize;
    while i + 2 < esds.len() {
        if esds[i] == 0x05 {
            let mut j = i + 1;
            let mut len = 0usize;
            let mut n = 0;
            while j < esds.len() && n < 4 {
                let b = esds[j];
                len = (len << 7) | (b & 0x7F) as usize;
                j += 1;
                n += 1;
                if b & 0x80 == 0 {
                    break;
                }
            }
            if len >= 2 && j + len <= esds.len() {
                return Some(esds[j..j + 2].to_vec());
            }
        }
        i += 1;
    }
    None
}
pub fn mp4_audio_name(f: &[u8; 4]) -> &'static str {
    match f {
        b"mp4a" => "AAC",
        b"Opus" => "Opus",
        b"fLaC" => "FLAC",
        b"ac-3" => "AC-3",
        b"ec-3" => "E-AC-3",
        b"alac" => "ALAC",
        _ => "未知音轨",
    }
}
#[derive(Debug, Clone, Copy)]
pub struct MediaTrackInfo {
    id: u32,
    timescale: u32,
    codec: Option<MediaCodec>,
    /// stsd 里的原始 4 字节（mp4a / Opus / fLaC ...），用来认音频编码
    fourcc: [u8; 4],
}
/// 解析 moov：拿到每个 track 的 id / timescale / 编码，顺带抓音频的 ASC
pub fn parse_moov(d: &[u8]) -> (Vec<MediaTrackInfo>, Vec<u8>) {
    let mut tracks = Vec::new();
    let mut asc = Vec::new();
    let mut traks: Vec<&[u8]> = Vec::new();
    walk_boxes(d, |ty, body| {
        if ty == b"trak" {
            traks.push(body);
        }
    });
    for tk in traks {
        let mut id = 0u32;
        let mut scale = 0u32;
        let mut codec = None;
        let mut fourcc = [0u8; 4];
        walk_boxes(tk, |ty, body| {
            if ty == b"tkhd" {
                // version 0：id 在 body[12..16]；version 1：body[20..24]
                id = if body[0] == 1 {
                    be32(body, 20)
                } else {
                    be32(body, 12)
                };
            } else if ty == b"mdia" {
                walk_boxes(body, |t2, b2| {
                    if t2 == b"mdhd" {
                        scale = if b2[0] == 1 {
                            be32(b2, 20)
                        } else {
                            be32(b2, 12)
                        };
                    } else if t2 == b"minf" {
                        walk_boxes(b2, |t3, b3| {
                            if t3 == b"stbl" {
                                walk_boxes(b3, |t4, b4| {
                                    if t4 == b"stsd" && b4.len() > 8 {
                                        walk_boxes(&b4[8..], |t5, b5| {
                                            if fourcc == [0u8; 4] {
                                                fourcc = [t5[0], t5[1], t5[2], t5[3]];
                                            }
                                            if codec.is_some() {
                                                return;
                                            }
                                            codec = match t5 {
                                                b"av01" => Some(MediaCodec::Av1),
                                                b"avc1" | b"avc3" => Some(MediaCodec::Avc),
                                                b"hvc1" | b"hev1" => Some(MediaCodec::Hevc),
                                                _ => None,
                                            };
                                            if t5 == b"mp4a" && asc.is_empty() {
                                                // 在 esds 里找 ASC；找不到就靠第一帧兜底
                                                let mut hit = None;
                                                let mut idx = 0;
                                                while idx + 8 <= b5.len() {
                                                    if &b5[idx + 4..idx + 8] == b"esds" {
                                                        let sz = be32(b5, idx) as usize;
                                                        if sz >= 8 && idx + sz <= b5.len() {
                                                            hit = find_asc(&b5[idx + 12..idx + sz]);
                                                            break;
                                                        }
                                                    }
                                                    idx += 1;
                                                }
                                                if let Some(a) = hit {
                                                    asc = a;
                                                }
                                            }
                                        });
                                    }
                                });
                            }
                        });
                    }
                });
            }
        });
        if id != 0 && scale != 0 {
            tracks.push(MediaTrackInfo {
                id,
                timescale: scale,
                codec,
                fourcc,
            });
        }
    }
    (tracks, asc)
}
/// mp4 里的音频：只是每一帧的位置，解码照样交给 symphonia
pub struct MediaMp4AudioTrack {
    #[allow(dead_code)] // 时钟刻度，只做记录，symphonia 自己带时基
    pub scale: u32,
    pub asc: Vec<u8>,
    pub samples: Vec<MediaDiskFrame>,
}
/// 增量读一个可能还在写的 fMP4。
pub struct MediaMp4Stream {
    file: std::fs::File,
    pub path: PathBuf,
    pos: u64,
    buf: Vec<u8>,
    buf_off: u64,
    seen_len: u64,
    last_growth: Instant,
    pub codec: Option<MediaCodec>,
    pub config: Vec<u8>,
    pub frames: Vec<MediaDiskFrame>,
    pub audio: Option<MediaMp4AudioTrack>,
    v_track: u32,
    v_scale: u32,
    v_next: u64,
    a_track: u32,
    a_scale: u32,
    a_next: u64,
    /// 音轨不是 AAC 时记下格式名（Opus / FLAC ...），上层据此退回 ffmpeg
    pub a_other: Option<&'static str>,
    got_init: bool,
    /// 第一个样本的原始时间戳（fMP4 的 tfdt 常常不从 0 起，B 站 HLS 尤其常见）。
    /// 所有 pts 都减掉它，让索引里的时间轴从 0 开始，seek/进度才对得上。
    base_pts: Option<f64>,
}
impl MediaMp4Stream {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let mut file =
            std::fs::File::open(&path).map_err(|e| format!("打不开 {}：{e}", path.display()))?;
        let mut head = [0u8; 8];
        read_some(&mut file, 0, &mut head)
            .map_err(|e| format!("读不了 {}：{e}", path.display()))?;
        let ty = &head[4..8];
        if ty != b"ftyp" && ty != b"moov" && ty != b"styp" && ty != b"moof" {
            return Err(format!("不是 mp4，开头 box 是 {:?}", ty));
        }
        let age = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .unwrap_or(Duration::from_secs(3600));
        Ok(Self {
            file,
            path,
            pos: 0,
            buf: Vec::new(),
            buf_off: 0,
            seen_len: 0,
            last_growth: Instant::now() - age,
            codec: None,
            config: Vec::new(),
            frames: Vec::new(),
            audio: None,
            v_track: 0,
            v_scale: 0,
            v_next: 0,
            a_track: 0,
            a_scale: 0,
            a_next: 0,
            a_other: None,
            got_init: false,
            base_pts: None,
        })
    }
    fn bytes_at(&mut self, off: u64, len: usize) -> Result<Vec<u8>, String> {
        if off >= self.buf_off && off + len as u64 <= self.buf_off + self.buf.len() as u64 {
            let s = (off - self.buf_off) as usize;
            return Ok(self.buf[s..s + len].to_vec());
        }
        if len <= 4 * 1024 * 1024 {
            let want = len.max(1024 * 1024);
            let mut b = vec![0u8; want];
            let n = read_some(&mut self.file, off, &mut b).map_err(|e| e.to_string())?;
            b.truncate(n);
            if n < len {
                return Err(format!("读不到 {len} 字节（只剩 {n}）"));
            }
            self.buf_off = off;
            self.buf = b;
            let s = 0;
            return Ok(self.buf[s..s + len].to_vec());
        }
        let mut b = vec![0u8; len];
        let n = read_some(&mut self.file, off, &mut b).map_err(|e| e.to_string())?;
        b.truncate(n);
        Ok(b)
    }
    /// 扫完已知的 box；返回新增的帧数（视频 + 音频）
    pub fn poll(&mut self) -> Result<usize, String> {
        let len = std::fs::metadata(&self.path)
            .map_err(|e| e.to_string())?
            .len();
        if len > self.seen_len {
            self.seen_len = len;
            self.last_growth = Instant::now();
        }
        let mut added = 0usize;
        loop {
            if self.pos + 8 > len {
                break;
            }
            let hb = self.bytes_at(self.pos, 8)?;
            let mut sz = be32(&hb, 0) as usize;
            let ty = [hb[4], hb[5], hb[6], hb[7]];
            let mut hdr = 8usize;
            if sz == 1 {
                if self.pos + 16 > len {
                    break;
                }
                let ext = self.bytes_at(self.pos + 8, 8)?;
                sz = be64(&ext, 0) as usize;
                hdr = 16;
            } else if sz == 0 {
                sz = (len - self.pos) as usize;
            }
            if sz < hdr || self.pos + sz as u64 > len {
                break; // 半截 box，等文件再长长
            }
            match &ty {
                b"ftyp" | b"styp" | b"free" | b"skip" | b"mdat" | b"sidx" => {}
                b"moov" => {
                    let body = self.bytes_at(self.pos, sz)?;
                    self.apply_moov(&body[hdr..]);
                }
                b"moof" => {
                    let body = self.bytes_at(self.pos, sz)?;
                    added += self.apply_moof(&body[hdr..], self.pos)?;
                }
                _ => {}
            }
            self.pos += sz as u64;
        }
        Ok(added)
    }
    fn apply_moov(&mut self, body: &[u8]) {
        let (tracks, asc) = parse_moov(body);
        self.got_init = true;
        for t in tracks {
            match t.codec {
                Some(c) => {
                    if self.codec.is_none() {
                        self.codec = Some(c);
                        self.v_track = t.id;
                        self.v_scale = t.timescale;
                    }
                }
                None => {
                    // 没有 stsd 编码信息的 track 就是音频
                    if self.a_track == 0 {
                        self.a_track = t.id;
                        self.a_scale = t.timescale;
                        if t.fourcc != *b"mp4a" {
                            self.a_other = Some(mp4_audio_name(&t.fourcc));
                        }
                    }
                }
            }
        }
        if self.a_scale == 0 && self.a_track != 0 {
            self.a_scale = 48000;
        }
        if !asc.is_empty() {
            self.audio = Some(MediaMp4AudioTrack {
                scale: if self.a_scale == 0 {
                    48000
                } else {
                    self.a_scale
                },
                asc,
                samples: Vec::new(),
            });
        }
    }
    fn apply_moof(&mut self, body: &[u8], moof_off: u64) -> Result<usize, String> {
        let mut added = 0usize;
        let mut trafs: Vec<&[u8]> = Vec::new();
        walk_boxes(body, |ty, b| {
            if ty == b"traf" {
                trafs.push(b);
            }
        });
        for tr in trafs {
            let mut track = 0u32;
            let mut tfhd_flags = 0u32;
            let mut base_off = 0u64;
            let mut def_dur = 0u32;
            let mut def_size = 0u32;
            let mut tfdt = 0u64;
            let mut have_tfdt = false;
            let mut run: Option<&[u8]> = None;
            walk_boxes(tr, |ty, b| match ty {
                b"tfhd" => {
                    tfhd_flags = ((b[1] as u32) << 16) | ((b[2] as u32) << 8) | b[3] as u32;
                    track = be32(b, 4);
                    let mut i = 8;
                    if tfhd_flags & 0x01 != 0 && i + 8 <= b.len() {
                        base_off = be64(b, i);
                        i += 8;
                    }
                    if tfhd_flags & 0x02 != 0 {
                        i += 4;
                    }
                    if tfhd_flags & 0x08 != 0 && i + 4 <= b.len() {
                        def_dur = be32(b, i);
                        i += 4;
                    }
                    if tfhd_flags & 0x10 != 0 && i + 4 <= b.len() {
                        def_size = be32(b, i);
                    }
                }
                b"tfdt" => {
                    if b[0] == 1 && b.len() >= 12 {
                        tfdt = be64(b, 4);
                    } else if b.len() >= 8 {
                        tfdt = be32(b, 4) as u64;
                    }
                    have_tfdt = true;
                }
                b"trun" => run = Some(b),
                _ => {}
            });
            let Some(rb) = run else { continue };
            let rf = ((rb[1] as u32) << 16) | ((rb[2] as u32) << 8) | rb[3] as u32;
            let count = be32(rb, 4) as usize;
            let mut i = 8usize;
            let mut data_off = 0i64;
            if rf & 0x01 != 0 && i + 4 <= rb.len() {
                data_off = be32(rb, i) as i32 as i64;
                i += 4;
            }
            let mut first_flags = 0u32;
            if rf & 0x04 != 0 && i + 4 <= rb.len() {
                first_flags = be32(rb, i);
                i += 4;
            }
            let abs_base = if tfhd_flags & 0x01 != 0 {
                base_off
            } else {
                moof_off
            };
            let mut cur = (abs_base as i64 + data_off) as u64;
            let mut acc = if have_tfdt {
                tfdt
            } else if track == self.v_track {
                self.v_next
            } else {
                self.a_next
            };
            let is_video = track == self.v_track && self.v_track != 0;
            let is_audio = self.a_track != 0 && track == self.a_track;
            for k in 0..count {
                let dur = if rf & 0x100 != 0 && i + 4 <= rb.len() {
                    let v = be32(rb, i);
                    i += 4;
                    v
                } else {
                    def_dur
                };
                let size = if rf & 0x200 != 0 && i + 4 <= rb.len() {
                    let v = be32(rb, i);
                    i += 4;
                    v
                } else {
                    def_size
                };
                let sflags = if rf & 0x400 != 0 && i + 4 <= rb.len() {
                    let v = be32(rb, i);
                    i += 4;
                    v
                } else if k == 0 && rf & 0x04 != 0 {
                    first_flags
                } else {
                    0
                };
                if rf & 0x800 != 0 && i + 4 <= rb.len() {
                    i += 4; // composition offset：直播流里基本是 0，忽略
                }
                let scale = if is_video {
                    if self.v_scale == 0 {
                        1000
                    } else {
                        self.v_scale
                    }
                } else if is_audio {
                    if self.a_scale == 0 {
                        48000
                    } else {
                        self.a_scale
                    }
                } else {
                    1000
                };
                let pts = acc as f64 / scale as f64;
                // 统一减掉第一个样本的时间戳，时间轴从 0 起
                let base = *self.base_pts.get_or_insert(pts);
                let pts = (pts - base).max(0.0);
                // sample_flags 的 bit24-25 是 sample_depends_on：2 = 帧内帧（关键帧）
                let key = ((sflags >> 24) & 0x3) == 2;
                if is_video && size > 0 {
                    self.frames.push(MediaDiskFrame {
                        pts,
                        key,
                        off: cur,
                        len: size,
                        raw: self.codec == Some(MediaCodec::Av1),
                    });
                    added += 1;
                } else if is_audio
                    && size > 0
                    && let Some(a) = &mut self.audio
                {
                    a.samples.push(MediaDiskFrame {
                        pts,
                        key: true,
                        off: cur,
                        len: size,
                        raw: true,
                    });
                }
                acc += dur as u64;
                cur += size as u64;
            }
            if is_video {
                self.v_next = acc;
            } else if is_audio {
                self.a_next = acc;
            }
        }
        Ok(added)
    }
    pub fn fps(&self) -> f64 {
        if self.frames.len() < 2 {
            return 0.0;
        }
        let span = self.frames[self.frames.len() - 1].pts - self.frames[0].pts;
        if span <= 0.0 {
            return 0.0;
        }
        (self.frames.len() - 1) as f64 / span
    }
    pub fn duration(&self) -> f64 {
        self.frames.last().map(|f| f.pts).unwrap_or(0.0)
            - self.frames.first().map(|f| f.pts).unwrap_or(0.0)
    }
    pub fn keyframe_at(&self, t: f64) -> usize {
        let mut idx = 0;
        for (i, f) in self.frames.iter().enumerate() {
            if f.pts <= t + 1e-6 {
                if f.key {
                    idx = i;
                }
            } else {
                break;
            }
        }
        idx
    }
    pub fn idle(&self) -> Duration {
        self.last_growth.elapsed()
    }
    pub fn read_frame(&mut self, i: usize) -> Result<Vec<u8>, String> {
        let fr = self.frames[i];
        let raw = self.bytes_at(fr.off, fr.len as usize)?;
        if fr.raw {
            return Ok(raw);
        }
        let mut out = Vec::with_capacity(raw.len() + 16);
        annex_b_to_end(&raw, &mut out);
        Ok(out)
    }
    pub fn read_audio(&mut self, i: usize) -> Result<Vec<u8>, String> {
        let Some(a) = &self.audio else {
            return Err("没有音频轨".into());
        };
        let fr = a.samples[i];
        self.bytes_at(fr.off, fr.len as usize)
    }
    pub fn probe_size(&mut self) -> Result<(usize, usize), String> {
        let codec = self.codec.ok_or("没找到视频轨")?;
        let mut dec = MediaDecoder::new(codec)?;
        if !self.config.is_empty() {
            let _ = dec.push(&self.config, 0);
        }
        for i in 0..self.frames.len().min(3) {
            if let Ok(raw) = self.read_frame(i)
                && let Ok(v) = dec.push(&raw, (self.frames[i].pts * 1000.0) as i64)
                && let Some(f) = v.first()
            {
                return Ok((f.w, f.h));
            }
        }
        if let Some(f) = dec.flush().first() {
            return Ok((f.w, f.h));
        }
        Err("开头几帧都没解出宽高".into())
    }
}
// ---------------------------------------------------------------- 播放线程
// ---------------------------------------------------------------- mp4 音轨
