//! 纯 Rust 播放媒体层：解析 FLV、驱动三种解码器、把画面转成 RGBA。
//!
//! 这一层不碰界面，也不起子进程。播放器线程按时间戳把帧喂进来，拿到的是可以直接
//! 上传纹理的 RGBA 缓冲。
//!
//! 两种 FLV 视频 tag 都要认：
//!   - 老式：`byte0 = frameType<<4 | codecId`，`byte1 = 包类型`
//!   - 增强式（B 站的 HEVC / AV1 用它）：`byte0` 最高位为 1，低 4 位是包类型，
//!     紧跟着 4 字节 FourCC（`hvc1` / `av01` / `avc1`）

use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// 支持的编码
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Avc,
    Hevc,
    Av1,
}

/// 一帧在码流里的位置与显示时间
#[derive(Debug, Clone)]
pub struct FrameRef {
    /// 显示时间（秒），取自 FLV tag 的时间戳
    pub pts: f64,
    /// 在 `FlvFile::data` 里的字节区间
    pub range: Range<usize>,
    /// 是不是关键帧（帧内编码），seek 只能落在这里
    pub key: bool,
}

/// 解析好的一个 FLV 文件
pub struct FlvFile {
    pub codec: Codec,
    /// 重拼后的码流：AVC/HEVC 是 Annex-B（带起始码），AV1 是原样的 OBU
    pub data: Vec<u8>,
    pub frames: Vec<FrameRef>,
    pub width: usize,
    pub height: usize,
    pub duration: f64,
    pub fps: f64,
}

impl FlvFile {
    /// 找出不晚于 `t` 的最后一个关键帧下标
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
}

/// FLV tag 头（11 字节）。字段定义跟 rs-rec-core 的 `flv::TagHeader` 保持一致。
struct TagHead {
    tag_type: u8,
    data_size: u32,
    timestamp: u32,
}

impl TagHead {
    fn parse(b: &[u8]) -> Self {
        Self {
            tag_type: b[0] & 0x1F,
            data_size: ((b[1] as u32) << 16) | ((b[2] as u32) << 8) | (b[3] as u32),
            // 时间戳是低 3 字节 + 高 1 字节
            timestamp: ((b[7] as u32) << 24)
                | ((b[4] as u32) << 16)
                | ((b[5] as u32) << 8)
                | (b[6] as u32),
        }
    }
}

/// 磁盘上的帧：只记位置，播到哪读到哪，不把码流囤在内存里
#[derive(Clone, Copy, Debug)]
pub struct DiskFrame {
    pub pts: f64,
    pub key: bool,
    /// 帧数据在文件里的绝对偏移
    pub off: u64,
    pub len: u32,
    /// true = 原样喂解码器（AV1 OBU）；false = length-prefix，读出来要转起始码
    pub raw: bool,
}

/// 增量读一个可能还在写的 FLV。
///
/// 和 [`load`] 的区别：不把整个文件读进内存，也不一次解析到底。每次 [`poll`](Self::poll)
/// 只把新写完的完整 tag 追加进索引，尾巴上的半截 tag 留在原地等下一轮。
/// 帧数据按偏移从盘上读，所以「边录边播」和「大文件播放」是同一套代码。
pub struct FlvStream {
    file: std::fs::File,
    pub path: PathBuf,
    /// 下一个待解析 tag 头的文件偏移
    pos: u64,
    /// 顺序读用的块缓冲。按 tag 跳读时命中它就免掉一次系统调用，
    /// 4GB 的文件也不至于为了扫索引跑几十万次 read。
    buf: Vec<u8>,
    buf_off: u64,
    /// 上次看到的文件长度
    seen_len: u64,
    /// 上一次变长（或打开）的时刻，用来区分「还在录」和「录完了」
    last_growth: Instant,
    pub codec: Option<Codec>,
    /// 解码器初始化数据（AVC/HEVC 是 Annex-B 参数集，AV1 空）
    pub config: Vec<u8>,
    pub frames: Vec<DiskFrame>,
}

impl FlvStream {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let mut file =
            std::fs::File::open(&path).map_err(|e| format!("打不开 {}：{e}", path.display()))?;
        let mut head = [0u8; 13];
        read_some(&mut file, 0, &mut head)
            .map_err(|e| format!("读不了 {}：{e}", path.display()))?;
        if &head[0..3] != b"FLV" {
            return Err(format!("不是 FLV，开头是 {:02X?}", &head[0..3]));
        }
        // 老文件一打开就该判"早就 idle 了"，不能因为刚打开就当成"还在长"
        let age = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .unwrap_or(Duration::from_secs(3600));
        let last_growth = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
        let seen_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            file,
            path,
            pos: 13,
            buf: Vec::new(),
            buf_off: 0,
            seen_len,
            last_growth,
            codec: None,
            config: Vec::new(),
            frames: Vec::new(),
        })
    }

    /// 从文件里取一段字节。优先命中块缓冲，不命中就以 `off` 为起点重填 1MB。
    fn bytes_at(&mut self, off: u64, len: usize) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = off + len as u64;
        if off >= self.buf_off && end <= self.buf_off + self.buf.len() as u64 {
            let s = (off - self.buf_off) as usize;
            return Ok(self.buf[s..s + len].to_vec());
        }
        let cap = (1usize << 20).max(len);
        self.buf.resize(cap, 0);
        let got = read_some(&mut self.file, off, &mut self.buf).map_err(|e| e.to_string())?;
        self.buf.truncate(got);
        self.buf_off = off;
        if got < len {
            return Err("读到的字节不够".into());
        }
        Ok(self.buf[..len].to_vec())
    }

    /// 把新写完的 tag 扫进来，返回新增的帧数
    pub fn poll(&mut self) -> Result<usize, String> {
        let len = self.file.metadata().map_err(|e| e.to_string())?.len();
        if len != self.seen_len {
            self.seen_len = len;
            self.last_growth = Instant::now();
        }
        let mut added = 0usize;
        loop {
            if self.pos + 11 > len {
                break;
            }
            let hb = self.bytes_at(self.pos, 11)?;
            let h = TagHead::parse(&hb);
            let total = 11u64 + h.data_size as u64 + 4;
            if self.pos + total > len {
                break; // 半截 tag，等文件再长长
            }
            if h.tag_type == 9 && h.data_size >= 5 {
                let b = self.bytes_at(self.pos + 11, 5)?;
                let is_ex = b[0] & 0x80 != 0;
                let (c, ptype, at, frame_type) = if is_ex {
                    let c = match &b[1..5] {
                        b"hvc1" | b"hev1" => Codec::Hevc,
                        b"av01" => Codec::Av1,
                        b"avc1" => Codec::Avc,
                        _ => {
                            self.pos += total;
                            continue;
                        }
                    };
                    (c, b[0] & 0x0F, 5usize, (b[0] >> 4) & 0x07)
                } else {
                    let c = match b[0] & 0x0F {
                        7 => Codec::Avc,
                        12 => Codec::Hevc,
                        _ => {
                            self.pos += total;
                            continue;
                        }
                    };
                    (c, b[1], 5usize, b[0] >> 4)
                };
                if self.codec.is_none() {
                    self.codec = Some(c);
                }
                let ts = h.timestamp as f64 / 1000.0;
                match ptype {
                    0 => {
                        let body = self.bytes_at(self.pos + 11, h.data_size as usize)?;
                        if c == Codec::Av1 {
                            // AV1 的 sequence header 本身就是一个 OBU，原样留着，
                            // 起播前先喂给解码器；转成 Annex-B 反而会把 OBU 头弄坏
                            self.config = body[at..].to_vec();
                        } else {
                            self.config = config_to_annex_b(c, &body[at..]);
                        }
                    }
                    1 | 3 => {
                        let extra = if is_ex && ptype == 1 { 3 } else { 0 };
                        let skip = at + extra;
                        if (skip as u32) <= h.data_size {
                            self.frames.push(DiskFrame {
                                pts: ts,
                                key: frame_type == 1,
                                off: self.pos + 11 + skip as u64,
                                len: h.data_size - skip as u32,
                                raw: c == Codec::Av1,
                            });
                            added += 1;
                        }
                    }
                    _ => {}
                }
            }
            self.pos += total;
        }
        Ok(added)
    }

    /// 从打开到现在一共录了多久（按帧时间戳算）
    pub fn duration(&self) -> f64 {
        match (self.frames.first(), self.frames.last()) {
            (Some(a), Some(b)) => (b.pts - a.pts).max(0.0),
            _ => 0.0,
        }
    }

    pub fn fps(&self) -> f64 {
        let d = self.duration();
        if d > 0.5 {
            self.frames.len() as f64 / d
        } else {
            60.0
        }
    }

    /// 找出不晚于 `t` 的最后一个关键帧下标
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

    /// 文件多久没长过了
    pub fn idle(&self) -> Duration {
        self.last_growth.elapsed()
    }

    /// 按索引读一帧并整理成解码器能吃的形态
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

    /// 解开头几帧拿宽高
    pub fn probe_size(&mut self) -> Result<(usize, usize), String> {
        let codec = self.codec.ok_or("没找到视频 tag")?;
        let mut dec = Decoder::new(codec)?;
        if !self.config.is_empty() {
            let _ = dec.push(&self.config, 0);
        }
        // H.265 要等下一帧开始才结束上一帧，推一帧往往还拿不到画面，推三帧再说
        for i in 0..self.frames.len().min(3) {
            if let Ok(raw) = self.read_frame(i) {
                if let Ok(v) = dec.push(&raw, (self.frames[i].pts * 1000.0) as i64) {
                    if let Some(f) = v.first() {
                        return Ok((f.w, f.h));
                    }
                }
            }
        }
        if let Some(f) = dec.flush().first() {
            return Ok((f.w, f.h));
        }
        Err("开头几帧都没解出宽高".into())
    }
}

/// 从文件指定偏移读满 buf；文件不够长时返回实际读到的字节数
fn read_some(f: &mut std::fs::File, off: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    f.seek(SeekFrom::Start(off))?;
    let mut got = 0usize;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

/// 一帧解码结果（平面 YUV 4:2:0，8 位）
pub struct Yuv {
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub w: usize,
    pub h: usize,
}

/// 三种解码器
pub enum Decoder {
    Avc(rusty_h264::Decoder),
    Hevc(rusty_h265::Decoder),
    Av1(rusty_av1d::Decoder),
}

impl Decoder {
    pub fn new(codec: Codec) -> Result<Self, String> {
        Ok(match codec {
            Codec::Avc => Decoder::Avc(rusty_h264::Decoder::new()),
            Codec::Hevc => Decoder::Hevc(rusty_h265::Decoder::new()),
            Codec::Av1 => {
                let mut s = rusty_av1d::Settings::new();
                s.set_n_threads(0);
                Decoder::Av1(
                    rusty_av1d::Decoder::with_settings(&s)
                        .map_err(|e| format!("建 AV1 解码器失败：{e:?}"))?,
                )
            }
        })
    }

    /// 送一个访问单元，返回这一次能取出的帧（0 或 1 帧）
    pub fn push(&mut self, au: &[u8], pts_ms: i64) -> Result<Vec<Yuv>, String> {
        let mut out = Vec::new();
        match self {
            Decoder::Avc(d) => match d.decode(au) {
                Ok(Some(f)) => out.push(Yuv {
                    y: f.y,
                    u: f.u,
                    v: f.v,
                    w: f.width,
                    h: f.height,
                }),
                Ok(None) => {}
                Err(e) => return Err(format!("H.264 解码失败：{e:?}")),
            },
            Decoder::Hevc(d) => {
                d.push_annexb(au, Some(pts_ms))
                    .map_err(|e| format!("H.265 送帧失败：{e:?}"))?;
                while let Ok(f) = d.next_frame() {
                    let mut buf = Vec::new();
                    f.write_yuv(&mut buf);
                    let (w, h) = (f.width, f.height);
                    let ys = w * h;
                    let cs = w.div_ceil(2) * h.div_ceil(2);
                    if buf.len() >= ys + cs * 2 {
                        out.push(Yuv {
                            y: buf[..ys].to_vec(),
                            u: buf[ys..ys + cs].to_vec(),
                            v: buf[ys + cs..ys + cs * 2].to_vec(),
                            w,
                            h,
                        });
                    }
                }
            }
            Decoder::Av1(d) => {
                use rusty_av1d::Rav1dError;
                let mut pending = false;
                loop {
                    if pending {
                        match d.send_pending_data() {
                            Ok(()) => pending = false,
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
    pub fn flush(&mut self) -> Vec<Yuv> {
        let mut out = Vec::new();
        match self {
            Decoder::Avc(_) => {}
            Decoder::Hevc(d) => {
                d.flush();
                while let Ok(f) = d.next_frame() {
                    let mut buf = Vec::new();
                    f.write_yuv(&mut buf);
                    let (w, h) = (f.width, f.height);
                    let ys = w * h;
                    let cs = w.div_ceil(2) * h.div_ceil(2);
                    if buf.len() >= ys + cs * 2 {
                        out.push(Yuv {
                            y: buf[..ys].to_vec(),
                            u: buf[ys..ys + cs].to_vec(),
                            v: buf[ys + cs..ys + cs * 2].to_vec(),
                            w,
                            h,
                        });
                    }
                }
            }
            Decoder::Av1(d) => {
                d.flush();
                take_av1(d, &mut out);
            }
        }
        out
    }
}

fn take_av1(d: &mut rusty_av1d::Decoder, out: &mut Vec<Yuv>) {
    use rusty_av1d::PlanarImageComponent as C;
    while let Ok(pic) = d.get_picture() {
        let (w, h) = (pic.width() as usize, pic.height() as usize);
        if pic.bit_depth() != 8 {
            continue;
        }
        // plane() 返回的是含行间填充的整块数据，要按 stride 逐行收紧
        let mut grab = |c: C, pw: usize, ph: usize| -> Vec<u8> {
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
        out.push(Yuv { y, u, v, w, h });
    }
}

/// 读一个 FLV，建立帧索引。顺带解第一帧拿到宽高。
/// 内部走 [`FlvStream`]，和边录边播共用同一套解析逻辑，不再各写一份。
pub fn load(path: &Path) -> Result<FlvFile, String> {
    let mut st = FlvStream::open(path)?;
    st.poll()?;
    let codec = st.codec.ok_or("没找到视频 tag")?;
    if st.frames.is_empty() {
        return Err("没有解出视频帧".into());
    }
    let mut data = Vec::new();
    data.extend_from_slice(&st.config);
    let mut frames = Vec::with_capacity(st.frames.len());
    for i in 0..st.frames.len() {
        let d = st.read_frame(i)?;
        let start = data.len();
        data.extend_from_slice(&d);
        frames.push(FrameRef {
            pts: st.frames[i].pts,
            range: start..data.len(),
            key: st.frames[i].key,
        });
    }
    let (width, height) = st.probe_size()?;
    let duration = st.duration();
    let fps = st.fps();
    Ok(FlvFile {
        codec,
        data,
        frames,
        width,
        height,
        duration,
        fps,
    })
}

fn annex_b_to_end(src: &[u8], out: &mut Vec<u8>) -> usize {
    let mut i = 0usize;
    let mut n = 0usize;
    while i + 4 <= src.len() {
        let len = u32::from_be_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]]) as usize;
        i += 4;
        if len == 0 || i + len > src.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&src[i..i + len]);
        i += len;
        n += 1;
    }
    n
}

fn config_to_annex_b(codec: Codec, rec: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    match codec {
        Codec::Avc => {
            if rec.len() < 7 {
                return out;
            }
            let num_sps = (rec[5] & 0x1F) as usize;
            let mut p = 6usize;
            for _ in 0..num_sps {
                if p + 2 > rec.len() {
                    return out;
                }
                let l = u16::from_be_bytes([rec[p], rec[p + 1]]) as usize;
                p += 2;
                if p + l > rec.len() {
                    return out;
                }
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(&rec[p..p + l]);
                p += l;
            }
            if p >= rec.len() {
                return out;
            }
            let num_pps = rec[p] as usize;
            p += 1;
            for _ in 0..num_pps {
                if p + 2 > rec.len() {
                    return out;
                }
                let l = u16::from_be_bytes([rec[p], rec[p + 1]]) as usize;
                p += 2;
                if p + l > rec.len() {
                    return out;
                }
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(&rec[p..p + l]);
                p += l;
            }
        }
        Codec::Hevc => {
            if rec.len() < 23 {
                return out;
            }
            let num_arrays = rec[22] as usize;
            let mut p = 23usize;
            for _ in 0..num_arrays {
                if p + 3 > rec.len() {
                    return out;
                }
                let num_nalus = u16::from_be_bytes([rec[p + 1], rec[p + 2]]) as usize;
                p += 3;
                for _ in 0..num_nalus {
                    if p + 2 > rec.len() {
                        return out;
                    }
                    let l = u16::from_be_bytes([rec[p], rec[p + 1]]) as usize;
                    p += 2;
                    if p + l > rec.len() {
                        return out;
                    }
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(&rec[p..p + l]);
                    p += l;
                }
            }
        }
        Codec::Av1 => {}
    }
    out
}

// ---------------------------------------------------------------- 颜色转换

/// 定点系数表：BT.709 有限范围（16~235）→ RGB
struct Tables {
    /// Y' = (y-16) * 1.164，放大 1024 倍
    yt: [i32; 256],
    rv: [i32; 256],
    gu: [i32; 256],
    gv: [i32; 256],
    bu: [i32; 256],
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = Tables {
            yt: [0; 256],
            rv: [0; 256],
            gu: [0; 256],
            gv: [0; 256],
            bu: [0; 256],
        };
        for i in 0..256 {
            let c = i as i32 - 16;
            let d = i as i32 - 128;
            t.yt[i] = (1.164 * c as f64 * 1024.0) as i32;
            t.rv[i] = (1.793 * d as f64 * 1024.0) as i32;
            t.gu[i] = (-0.213 * d as f64 * 1024.0) as i32;
            t.gv[i] = (-0.533 * d as f64 * 1024.0) as i32;
            t.bu[i] = (2.112 * d as f64 * 1024.0) as i32;
        }
        t
    })
}

/// 把一帧平面 YUV 4:2:0 转成 RGBA（每像素 4 字节），直接写进 `out`
pub fn to_rgba(src: &Yuv, out: &mut [u8]) {
    let (w, h) = (src.w, src.h);
    to_rgba_scaled(src, out, w, h);
}

/// 转成 `ow`×`oh` 的 RGBA。等比缩小走最近邻采样，输出缓冲按 ow×oh×4 准备。
///
/// 单线程转 1080p 要 8.7 ms，比解码本身还贵，60 帧根本陪不起；按行切带并行
/// 之后 4 线程 2.3 ms、8 线程 1.7 ms。缩到 720p 还能再省一半，并且少往 GPU
/// 传 4 MB。块太小的帧（比如缩略图）直接单线程，省得 spawn 比干活还久。
pub fn to_rgba_scaled(src: &Yuv, out: &mut [u8], ow: usize, oh: usize) {
    let t = tables();
    let (w, h) = (src.w, src.h);
    debug_assert!(out.len() >= ow * oh * 4);
    // 只在真缩小时才需要列映射表
    let xmap: Vec<usize> = if ow == w {
        Vec::new()
    } else {
        (0..ow).map(|x| x * w / ow).collect()
    };
    let threads = if oh >= 128 {
        std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(4)
            .clamp(1, 8)
    } else {
        1
    };
    if threads <= 1 {
        rgba_rows(src, t, out, ow, oh, &xmap, 0, oh);
        return;
    }
    let band = oh.div_ceil(threads);
    std::thread::scope(|s| {
        for (i, chunk) in out.chunks_mut(band * ow * 4).enumerate() {
            let r0 = i * band;
            if r0 >= oh {
                break;
            }
            let r1 = (r0 + band).min(oh);
            let xm = &xmap;
            s.spawn(move || rgba_rows(src, t, chunk, ow, oh, xm, r0, r1));
        }
    });
}

/// 只转目标第 [r0, r1) 行，写进 `out` 的第 0 行开始，方便分块并行
#[allow(clippy::too_many_arguments)]
fn rgba_rows(
    src: &Yuv,
    t: &Tables,
    out: &mut [u8],
    ow: usize,
    oh: usize,
    xmap: &[usize],
    r0: usize,
    r1: usize,
) {
    let (w, h) = (src.w, src.h);
    let cw = w.div_ceil(2);
    let identity = ow == w && oh == h;
    for orow in r0..r1 {
        let line = &mut out[(orow - r0) * ow * 4..(orow - r0 + 1) * ow * 4];
        if identity {
            let yrow = &src.y[orow * w..orow * w + w];
            let urow = &src.u[(orow / 2) * cw..(orow / 2) * cw + cw];
            let vrow = &src.v[(orow / 2) * cw..(orow / 2) * cw + cw];
            // 每两个像素共用一组 U/V，省一半查表
            for col in (0..w).step_by(2) {
                let ci = col >> 1;
                let guv = t.gu[urow[ci] as usize] + t.gv[vrow[ci] as usize];
                let rv = t.rv[vrow[ci] as usize];
                let bu = t.bu[urow[ci] as usize];
                for k in 0..2.min(w - col) {
                    let yy = t.yt[yrow[col + k] as usize];
                    let r = ((yy + rv) >> 10).clamp(0, 255) as u8;
                    let g = ((yy + guv) >> 10).clamp(0, 255) as u8;
                    let b = ((yy + bu) >> 10).clamp(0, 255) as u8;
                    let px = u32::from_le_bytes([r, g, b, 255]);
                    line[(col + k) * 4..(col + k) * 4 + 4].copy_from_slice(&px.to_le_bytes());
                }
            }
        } else {
            let sy = orow * h / oh;
            let yrow = &src.y[sy * w..sy * w + w];
            let urow = &src.u[(sy / 2) * cw..(sy / 2) * cw + cw];
            let vrow = &src.v[(sy / 2) * cw..(sy / 2) * cw + cw];
            for (ox, &sx) in xmap.iter().enumerate() {
                let ci = sx >> 1;
                let yy = t.yt[yrow[sx] as usize];
                let r = ((yy + t.rv[vrow[ci] as usize]) >> 10).clamp(0, 255) as u8;
                let g = ((yy + t.gu[urow[ci] as usize] + t.gv[vrow[ci] as usize]) >> 10)
                    .clamp(0, 255) as u8;
                let b = ((yy + t.bu[urow[ci] as usize]) >> 10).clamp(0, 255) as u8;
                let px = u32::from_le_bytes([r, g, b, 255]);
                line[ox * 4..ox * 4 + 4].copy_from_slice(&px.to_le_bytes());
            }
        }
    }
}

/// 按显示档位算输出尺寸：等比缩、宽高取偶数（纹理对齐更友好）
fn scaled_size(w: usize, h: usize, max_h: Option<usize>) -> (usize, usize) {
    let Some(mh) = max_h else { return (w, h) };
    if mh >= h || h == 0 {
        return (w, h);
    }
    let oh = (mh & !1).max(2);
    let ow = ((w as u64 * oh as u64 / h as u64) as usize) & !1;
    (ow.max(2), oh)
}

// ---------------------------------------------------------------- 音轨

/// AAC 采样率索引表（AudioSpecificConfig 里的 4 bit）
const AAC_RATES: [u32; 16] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350, 0, 0,
    0,
];

/// FLV 里的 AAC 音轨：拼成 ADTS，symphonia 能直接当 .aac 读
pub struct AudioTrack {
    /// 带 ADTS 头的完整码流
    pub adts: Vec<u8>,
    /// 每一帧的 PTS（秒），与 ADTS 里的帧一一对应
    pub stamps: Vec<f64>,
    pub rate: u32,
    pub channels: u32,
}

/// 音轨解析失败的原因。区分开是为了：没音轨就别白起 ffmpeg，
/// 非 AAC（Opus/MP3/Nellymoser…）才真的需要 ffmpeg 兜底。
#[derive(Debug)]
pub enum AudioError {
    /// 文件里根本没有音轨（纯视频录制）
    NoTrack,
    /// 有音轨，但不是纯 Rust 能解的 AAC
    Unsupported(&'static str),
    /// 读文件、配置损坏之类
    Other(String),
}

impl std::fmt::Display for AudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AudioError::NoTrack => write!(f, "文件里没有音轨"),
            AudioError::Unsupported(n) => write!(f, "音轨是 {n}，纯 Rust 只解 AAC"),
            AudioError::Other(e) => write!(f, "{e}"),
        }
    }
}

/// FLV SoundFormat 的人类可读名字（规范值，13 是 B 站扩展的 Opus）
fn sound_format_name(fmt: u8) -> &'static str {
    match fmt {
        0 | 3 => "PCM",
        1 => "ADPCM",
        2 | 14 => "MP3",
        4 | 5 | 6 => "Nellymoser",
        7 | 8 => "G.711",
        10 => "AAC",
        11 => "Speex",
        13 => "Opus",
        _ => "未知音频格式",
    }
}

/// 增强式 FLV 的音频四字符码（B 站目前只用在视频上，这里防一手）
fn fourcc_audio_name(fourcc: &[u8]) -> &'static str {
    match fourcc {
        b"Opus" | b"opus" => "Opus",
        b"fLaC" | b"flac" => "FLAC",
        b"mp4a" => "AAC",
        b".mp3" => "MP3",
        _ => "未知音频格式",
    }
}

/// 解析 FLV 音轨。只解 AAC；遇到 Opus 这类返回 Unsupported，由调用方交给 ffmpeg，
/// 保证「高清音频」这些格式不会因为走纯 Rust 而丢功能。
pub fn load_audio(path: &Path) -> Result<AudioTrack, AudioError> {
    let bytes = std::fs::read(path)
        .map_err(|e| AudioError::Other(format!("读不了 {}：{e}", path.display())))?;
    let mut pos = 13usize;
    let mut asc: Option<Vec<u8>> = None;
    let mut parts: Vec<(f64, Vec<u8>)> = Vec::new();
    let mut other_name: Option<&'static str> = None;
    let mut saw_audio = false;
    while pos + 11 <= bytes.len() {
        let tag_type = bytes[pos];
        let size = ((bytes[pos + 1] as usize) << 16)
            | ((bytes[pos + 2] as usize) << 8)
            | bytes[pos + 3] as usize;
        let ts = ((bytes[pos + 7] as u32) << 24
            | (bytes[pos + 4] as u32) << 16
            | (bytes[pos + 5] as u32) << 8
            | bytes[pos + 6] as u32) as f64
            / 1000.0;
        let body_start = pos + 11;
        let body_end = body_start + size;
        if body_end > bytes.len() {
            break;
        }
        // tag 8 = 音频；高 4 位是 SoundFormat
        if tag_type == 8 && size >= 1 {
            saw_audio = true;
            let body = &bytes[body_start..body_end];
            let fmt = body[0] >> 4;
            if fmt == 10 && size >= 2 {
                // AAC：body[1] 0=配置 1=裸帧
                match body[1] {
                    0 => asc = Some(body[2..].to_vec()),
                    1 => parts.push((ts, body[2..].to_vec())),
                    _ => {}
                }
            } else if fmt != 10 {
                // 15 = Device-specific：增强式 FLV 会在 body[1..5] 放 FourCC
                let name = if fmt == 15 && size >= 5 {
                    fourcc_audio_name(&body[1..5])
                } else {
                    sound_format_name(fmt)
                };
                other_name.get_or_insert(name);
            }
        }
        pos = body_end + 4;
    }
    if !saw_audio {
        return Err(AudioError::NoTrack);
    }
    // 只要出现过非 AAC 音轨，就交给 ffmpeg（Opus/FLAC 等）
    if let Some(name) = other_name {
        return Err(AudioError::Unsupported(name));
    }
    let asc = asc.ok_or_else(|| AudioError::Other("没有 AAC 音频配置".into()))?;
    let (rate, channels, object_type, sfi) = parse_asc(&asc).map_err(AudioError::Other)?;
    if parts.is_empty() {
        return Err(AudioError::Other("没有 AAC 音频帧".into()));
    }
    let profile = object_type.saturating_sub(1).min(3);
    let mut adts = Vec::with_capacity(parts.iter().map(|(_, d)| d.len() + 7).sum());
    let mut stamps = Vec::with_capacity(parts.len());
    for (ts, d) in parts {
        adts.extend_from_slice(&adts_header(d.len(), profile, sfi, channels));
        adts.extend_from_slice(&d);
        stamps.push(ts);
    }
    // 自检：第一帧头必须是 ADTS syncword，拼歪了就宁可交回 ffmpeg，别静音
    if adts.len() < 7 || adts[0] != 0xFF || (adts[1] & 0xF0) != 0xF0 {
        return Err(AudioError::Other("拼出来的 ADTS 头不对".into()));
    }
    Ok(AudioTrack {
        adts,
        stamps,
        rate,
        channels,
    })
}

/// AudioSpecificConfig：5 bit 类型 + 4 bit 采样率索引 + 4 bit 声道数
fn parse_asc(asc: &[u8]) -> Result<(u32, u32, u8, u8), String> {
    if asc.len() < 2 {
        return Err("AAC 配置太短".into());
    }
    let object_type = asc[0] >> 3;
    let sfi = ((asc[0] & 0x07) << 1) | (asc[1] >> 7);
    let channels = (asc[1] >> 3) & 0x0F;
    let rate = AAC_RATES
        .get(sfi as usize)
        .copied()
        .filter(|r| *r > 0)
        .ok_or_else(|| format!("AAC 采样率索引非法：{sfi}"))?;
    if channels == 0 {
        return Err("AAC 声道数为 0".into());
    }
    Ok((rate, channels as u32, object_type, sfi))
}

/// 7 字节 ADTS 头（无 CRC）：每帧前面贴一个，symphonia 的 adts reader 才认
fn adts_header(frame_len: usize, profile: u8, sfi: u8, channels: u32) -> [u8; 7] {
    let len = frame_len + 7;
    let ch = (channels & 0x07) as u8;
    [
        0xFF,
        0xF1,
        ((profile & 0x03) << 6) | ((sfi & 0x0F) << 2) | (ch >> 2),
        ((ch & 0x03) << 6) | (((len >> 11) & 0x03) as u8),
        ((len >> 3) & 0xFF) as u8,
        (((len & 0x07) << 5) as u8) | 0x1F,
        0xFC,
    ]
}

// ---------------------------------------------------------------- 音频增量读

/// 音频的增量读取。只认 AAC；遇到别的格式记下名字，让上层交回 ffmpeg。
///
/// 跟 [`FlvStream`] 一个思路：每次 [`poll`](Self::poll) 只处理新写完的完整 tag，
/// 把 ADTS 码流追加给调用方，正在录的文件因此也能边写边听。
pub struct AudioStream {
    file: std::fs::File,
    pos: u64,
    buf: Vec<u8>,
    buf_off: u64,
    seen_len: u64,
    last_growth: Instant,
    asc: Option<Vec<u8>>,
    pub rate: u32,
    pub channels: u32,
    /// 出现过非 AAC 音轨时记下格式名（Opus / FLAC ...）
    pub other: Option<&'static str>,
    pub saw_audio: bool,
}

impl AudioStream {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let mut file =
            std::fs::File::open(path).map_err(|e| format!("打不开 {}：{e}", path.display()))?;
        let mut head = [0u8; 13];
        read_some(&mut file, 0, &mut head)
            .map_err(|e| format!("读不了 {}：{e}", path.display()))?;
        if &head[0..3] != b"FLV" {
            return Err("不是 FLV".into());
        }
        let age = std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .unwrap_or(Duration::from_secs(3600));
        let last_growth = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
        let seen_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            file,
            pos: 13,
            buf: Vec::new(),
            buf_off: 0,
            seen_len,
            last_growth,
            asc: None,
            rate: 48000,
            channels: 2,
            other: None,
            saw_audio: false,
        })
    }

    /// 从文件里取一段字节，命中块缓冲就免掉一次系统调用
    fn bytes_at(&mut self, off: u64, len: usize) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = off + len as u64;
        if off >= self.buf_off && end <= self.buf_off + self.buf.len() as u64 {
            let s = (off - self.buf_off) as usize;
            return Ok(self.buf[s..s + len].to_vec());
        }
        let cap = (1usize << 20).max(len);
        self.buf.resize(cap, 0);
        let got = read_some(&mut self.file, off, &mut self.buf).map_err(|e| e.to_string())?;
        self.buf.truncate(got);
        self.buf_off = off;
        if got < len {
            return Err("读到的字节不够".into());
        }
        Ok(self.buf[..len].to_vec())
    }

    /// 扫到文件当前末尾，把 `ts >= min_ts` 的 AAC 帧拼成 ADTS 追加进 out。
    /// 返回追加的帧数。
    pub fn poll(&mut self, out: &mut Vec<u8>, min_ts: f64) -> Result<usize, String> {
        let len = self.file.metadata().map_err(|e| e.to_string())?.len();
        if len != self.seen_len {
            self.seen_len = len;
            self.last_growth = Instant::now();
        }
        let mut n = 0usize;
        loop {
            if self.pos + 11 > len {
                break;
            }
            let hb = self.bytes_at(self.pos, 11)?;
            let h = TagHead::parse(&hb);
            let total = 11u64 + h.data_size as u64 + 4;
            if self.pos + total > len {
                break; // 半截 tag
            }
            if h.tag_type == 8 && h.data_size >= 1 {
                let body = self.bytes_at(self.pos + 11, h.data_size as usize)?;
                self.saw_audio = true;
                let fmt = body[0] >> 4;
                if fmt == 10 && body.len() >= 2 {
                    match body[1] {
                        0 => {
                            let asc = body[2..].to_vec();
                            if let Ok((rate, ch, _, _)) = parse_asc(&asc) {
                                self.rate = rate;
                                self.channels = ch;
                                self.asc = Some(asc);
                            }
                        }
                        1 => {
                            let ts = h.timestamp as f64 / 1000.0;
                            if ts >= min_ts - 1e-3 {
                                if let Some(asc) = &self.asc {
                                    if let Ok((_, _, profile, sfi)) = parse_asc(asc) {
                                        out.extend_from_slice(&adts_header(
                                            body.len() - 2,
                                            profile,
                                            sfi,
                                            self.channels,
                                        ));
                                        out.extend_from_slice(&body[2..]);
                                        n += 1;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                } else if fmt != 10 {
                    let name = if fmt == 15 && body.len() >= 5 {
                        fourcc_audio_name(&body[1..5])
                    } else {
                        sound_format_name(fmt)
                    };
                    self.other = Some(name);
                }
            }
            self.pos += total;
        }
        Ok(n)
    }

    /// 文件多久没长过了
    pub fn idle(&self) -> Duration {
        self.last_growth.elapsed()
    }
}

// ---------------------------------------------------------- fMP4（HLS 录制产物）
//
// B 站 AV1 只有 HLS，录播姬落盘是 fMP4：一个 ftyp+moov 的 init 段，后面
// `moof`+`mdat` 一片一片追加（一片约 1 秒）。moof 里的 trun 给出每帧的大小/
// 时长/偏移，mdat 里是实际数据，两种 track（视频、音频）混在同一个 mdat。
//
// 增量解析和 FLV 那套是同一个思路：只扫 box 头，记下每帧的偏移，播到哪读到哪，
// 尾巴上的半截 box 留在原地等文件变长。

fn be32(b: &[u8], i: usize) -> u32 {
    ((b[i] as u32) << 24) | ((b[i + 1] as u32) << 16) | ((b[i + 2] as u32) << 8) | b[i + 3] as u32
}

fn be64(b: &[u8], i: usize) -> u64 {
    ((be32(b, i) as u64) << 32) | be32(b, i + 4) as u64
}

/// 遍历一层 box，回调拿到类型和 body（已去掉 box 头）
fn walk_boxes<'a>(d: &'a [u8], mut f: impl FnMut(&'a [u8], &'a [u8])) {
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

fn find_box<'a>(d: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut hit = None;
    walk_boxes(d, |ty, body| {
        if hit.is_none() && ty == name {
            hit = Some(body);
        }
    });
    hit
}

/// esds 里的 AudioSpecificConfig（tag 0x05）：symphonia 解裸 AAC 要用它拼 ADTS
fn find_asc(esds: &[u8]) -> Option<Vec<u8>> {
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

fn mp4_audio_name(f: &[u8; 4]) -> &'static str {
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
struct TrackInfo {
    id: u32,
    timescale: u32,
    codec: Option<Codec>,
    /// stsd 里的原始 4 字节（mp4a / Opus / fLaC ...），用来认音频编码
    fourcc: [u8; 4],
}

/// 解析 moov：拿到每个 track 的 id / timescale / 编码，顺带抓音频的 ASC
fn parse_moov(d: &[u8]) -> (Vec<TrackInfo>, Vec<u8>) {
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
                                                b"av01" => Some(Codec::Av1),
                                                b"avc1" | b"avc3" => Some(Codec::Avc),
                                                b"hvc1" | b"hev1" => Some(Codec::Hevc),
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
            tracks.push(TrackInfo {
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
pub struct Mp4AudioTrack {
    pub scale: u32,
    pub asc: Vec<u8>,
    pub samples: Vec<DiskFrame>,
}

/// 增量读一个可能还在写的 fMP4。
pub struct Mp4Stream {
    file: std::fs::File,
    pub path: PathBuf,
    pos: u64,
    buf: Vec<u8>,
    buf_off: u64,
    seen_len: u64,
    last_growth: Instant,
    pub codec: Option<Codec>,
    pub config: Vec<u8>,
    pub frames: Vec<DiskFrame>,
    pub audio: Option<Mp4AudioTrack>,
    v_track: u32,
    v_scale: u32,
    v_next: u64,
    a_track: u32,
    a_scale: u32,
    a_next: u64,
    /// 音轨不是 AAC 时记下格式名（Opus / FLAC ...），上层据此退回 ffmpeg
    pub a_other: Option<&'static str>,
    got_init: bool,
}

impl Mp4Stream {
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
            self.audio = Some(Mp4AudioTrack {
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
                // sample_flags 的 bit24-25 是 sample_depends_on：2 = 帧内帧（关键帧）
                let key = ((sflags >> 24) & 0x3) == 2;
                if is_video && size > 0 {
                    self.frames.push(DiskFrame {
                        pts,
                        key,
                        off: cur,
                        len: size,
                        raw: self.codec == Some(Codec::Av1),
                    });
                    added += 1;
                } else if is_audio && size > 0 {
                    if let Some(a) = &mut self.audio {
                        a.samples.push(DiskFrame {
                            pts,
                            key: true,
                            off: cur,
                            len: size,
                            raw: true,
                        });
                    }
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
        let mut dec = Decoder::new(codec)?;
        if !self.config.is_empty() {
            let _ = dec.push(&self.config, 0);
        }
        for i in 0..self.frames.len().min(3) {
            if let Ok(raw) = self.read_frame(i) {
                if let Ok(v) = dec.push(&raw, (self.frames[i].pts * 1000.0) as i64) {
                    if let Some(f) = v.first() {
                        return Ok((f.w, f.h));
                    }
                }
            }
        }
        if let Some(f) = dec.flush().first() {
            return Ok((f.w, f.h));
        }
        Err("开头几帧都没解出宽高".into())
    }
}

// ---------------------------------------------------------------- 播放线程

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::thread::JoinHandle;

// ---------------------------------------------------------------- mp4 音轨

/// 音频源的统一接口：FLV 和 fMP4 都往同一条 symphonia 路径喂 ADTS 字节流。
pub trait AudioSrc: Send {
    fn poll(&mut self, out: &mut Vec<u8>, min_ts: f64) -> Result<usize, String>;
    fn idle(&self) -> Duration;
    fn rate(&self) -> u32;
    fn channels(&self) -> u32;
    fn other(&self) -> Option<&'static str>;
    fn saw_audio(&self) -> bool;
}

impl AudioSrc for AudioStream {
    fn poll(&mut self, out: &mut Vec<u8>, min_ts: f64) -> Result<usize, String> {
        AudioStream::poll(self, out, min_ts)
    }
    fn idle(&self) -> Duration {
        AudioStream::idle(self)
    }
    fn rate(&self) -> u32 {
        self.rate
    }
    fn channels(&self) -> u32 {
        self.channels
    }
    fn other(&self) -> Option<&'static str> {
        self.other
    }
    fn saw_audio(&self) -> bool {
        self.saw_audio
    }
}

/// mp4 的音轨。mp4 里的 AAC 帧没有 ADTS 头，这里按 ASC 补一个，
/// 后面就和 FLV 的 AAC 走完全一样的一条路（同一个 symphonia 解码线程）。
/// 音轨不是 AAC（mp4 也能装 Opus）时记下格式名，让上层退回 ffmpeg。
pub struct Mp4AudioStream {
    st: Mp4Stream,
    sent: usize,
    pub rate: u32,
    pub channels: u32,
    pub other: Option<&'static str>,
    pub saw_audio: bool,
}

impl Mp4AudioStream {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let mut st = Mp4Stream::open(path)?;
        st.poll()?;
        let (rate, channels) = st
            .audio
            .as_ref()
            .and_then(|a| parse_asc(&a.asc).ok())
            .map(|(r, c, _, _)| (r, c))
            .unwrap_or((48000, 2));
        let other = st.a_other;
        let saw = st.audio.is_some() || other.is_some();
        Ok(Self {
            st,
            sent: 0,
            rate,
            channels,
            other,
            saw_audio: saw,
        })
    }

    pub fn poll(&mut self, out: &mut Vec<u8>, min_ts: f64) -> Result<usize, String> {
        self.st.poll()?;
        let Some(asc) = self.st.audio.as_ref().map(|a| a.asc.clone()) else {
            return Ok(0);
        };
        let (rate, ch, object_type, sfi) = parse_asc(&asc)?;
        self.rate = rate;
        self.channels = ch;
        let profile = object_type.saturating_sub(1).min(3);
        let total = self.st.audio.as_ref().map(|a| a.samples.len()).unwrap_or(0);
        let mut n = 0usize;
        while self.sent < total {
            let i = self.sent;
            self.sent += 1;
            let pts = self
                .st
                .audio
                .as_ref()
                .map(|a| a.samples[i].pts)
                .unwrap_or(0.0);
            if pts < min_ts - 1e-3 {
                continue;
            }
            let data = self.st.read_audio(i)?;
            if data.is_empty() {
                continue;
            }
            out.extend_from_slice(&adts_header(data.len(), profile, sfi, ch));
            out.extend_from_slice(&data);
            n += 1;
        }
        Ok(n)
    }

    pub fn idle(&self) -> Duration {
        self.st.idle()
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    pub fn other(&self) -> Option<&'static str> {
        self.other
    }

    pub fn saw_audio(&self) -> bool {
        self.saw_audio
    }
}

impl AudioSrc for Mp4AudioStream {
    fn poll(&mut self, out: &mut Vec<u8>, min_ts: f64) -> Result<usize, String> {
        Mp4AudioStream::poll(self, out, min_ts)
    }
    fn idle(&self) -> Duration {
        Mp4AudioStream::idle(self)
    }
    fn rate(&self) -> u32 {
        self.rate
    }
    fn channels(&self) -> u32 {
        self.channels
    }
    fn other(&self) -> Option<&'static str> {
        self.other
    }
    fn saw_audio(&self) -> bool {
        self.saw_audio
    }
}

/// 音频源按容器分派（FLV / fMP4）
pub fn open_audio(path: &Path) -> Result<Box<dyn AudioSrc>, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("打不开 {}：{e}", path.display()))?;
    let mut head = [0u8; 8];
    read_some(&mut f, 0, &mut head).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
    drop(f);
    if &head[0..3] == b"FLV" {
        Ok(Box::new(AudioStream::open(path)?))
    } else {
        Ok(Box::new(Mp4AudioStream::open(path)?))
    }
}

/// 播放器只认这十来个动作，FLV 和 fMP4 都能提供。
/// AV1 走 HLS，落盘是 mp4；AVC/HEVC 是 FLV，所以两个容器都得能喂给同一个播放线程。
pub trait StreamSrc: Send {
    fn codec(&self) -> Option<Codec>;
    fn config(&self) -> &[u8];
    fn frames(&self) -> &[DiskFrame];
    fn poll(&mut self) -> Result<usize, String>;
    fn read_frame(&mut self, i: usize) -> Result<Vec<u8>, String>;
    fn idle(&self) -> Duration;
    fn duration(&self) -> f64;
    fn fps(&self) -> f64;
    fn keyframe_at(&self, t: f64) -> usize;
    fn probe_size(&mut self) -> Result<(usize, usize), String>;
}

impl StreamSrc for FlvStream {
    fn codec(&self) -> Option<Codec> {
        self.codec
    }
    fn config(&self) -> &[u8] {
        &self.config
    }
    fn frames(&self) -> &[DiskFrame] {
        &self.frames
    }
    fn poll(&mut self) -> Result<usize, String> {
        FlvStream::poll(self)
    }
    fn read_frame(&mut self, i: usize) -> Result<Vec<u8>, String> {
        FlvStream::read_frame(self, i)
    }
    fn idle(&self) -> Duration {
        FlvStream::idle(self)
    }
    fn duration(&self) -> f64 {
        FlvStream::duration(self)
    }
    fn fps(&self) -> f64 {
        FlvStream::fps(self)
    }
    fn keyframe_at(&self, t: f64) -> usize {
        FlvStream::keyframe_at(self, t)
    }
    fn probe_size(&mut self) -> Result<(usize, usize), String> {
        FlvStream::probe_size(self)
    }
}

impl StreamSrc for Mp4Stream {
    fn codec(&self) -> Option<Codec> {
        self.codec
    }
    fn config(&self) -> &[u8] {
        &self.config
    }
    fn frames(&self) -> &[DiskFrame] {
        &self.frames
    }
    fn poll(&mut self) -> Result<usize, String> {
        Mp4Stream::poll(self)
    }
    fn read_frame(&mut self, i: usize) -> Result<Vec<u8>, String> {
        Mp4Stream::read_frame(self, i)
    }
    fn idle(&self) -> Duration {
        Mp4Stream::idle(self)
    }
    fn duration(&self) -> f64 {
        Mp4Stream::duration(self)
    }
    fn fps(&self) -> f64 {
        Mp4Stream::fps(self)
    }
    fn keyframe_at(&self, t: f64) -> usize {
        Mp4Stream::keyframe_at(self, t)
    }
    fn probe_size(&mut self) -> Result<(usize, usize), String> {
        Mp4Stream::probe_size(self)
    }
}

/// 按文件头认容器：FLV 是 `FLV`，HLS 录制是 `....ftyp`
fn open_stream(path: &Path) -> Result<Box<dyn StreamSrc>, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("打不开 {}：{e}", path.display()))?;
    let mut head = [0u8; 8];
    read_some(&mut f, 0, &mut head).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
    drop(f);
    if &head[0..3] == b"FLV" {
        Ok(Box::new(FlvStream::open(path)?))
    } else {
        Ok(Box::new(Mp4Stream::open(path)?))
    }
}

/// 一次播放任务：后台线程按帧自己的时间戳把 RGBA 送进通道
pub struct Playback {
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    pub width: usize,
    pub height: usize,
    pub fps: f64,
    pub duration: f64,
    /// 实际起播时刻（落在关键帧上，可能比请求的 offset 早一个 GOP）
    pub start: f64,
}

impl Playback {
    /// 起播。先把已经录下来的部分扫一遍（要马上知道宽高好建纹理），再交给后台线程
    /// 一边播一边追。`max_h` 是显示档位的目标高度，None 表示按原始分辨率出图。
    pub fn start(
        file: PathBuf,
        offset: f64,
        max_h: Option<usize>,
        tx: SyncSender<Vec<u8>>,
    ) -> Result<Self, String> {
        let mut st = open_stream(&file)?;
        // 先把定时器精度提上来，sleep 才不会按 15.6ms 一跳
        raise_timer_resolution();
        st.poll()?;
        // 正在录的文件刚开播时可能还没有视频帧，等一小会儿（最多 3 秒）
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
        let fps_now = st.fps();
        let px_rate = (sw * sh) as f64 * fps_now;
        // 纯软解的上限。1080p60 解码是 14ms/帧，帧预算 16.7ms，靠边但能长期跑；
        // 再往上（4K、1080p120）就真的陪不起了，交给 ffmpeg 多线程/硬解。
        // 留一点余量：探测出来的帧率是 (帧数-1)/时长，59.94 会算成 60.03
        const RUST_MAX_PX_RATE: f64 = 1920.0 * 1080.0 * 63.0;
        if px_rate > RUST_MAX_PX_RATE {
            return Err(format!(
                "源是 {sw}x{sh}@{fps_now:.0}，纯 Rust 软解陪不起（上限 1080p60），已交给 ffmpeg"
            ));
        }
        let start = st.keyframe_at(offset);
        let start_pts = st.frames()[start].pts;
        let (width, height) = scaled_size(sw, sh, max_h);
        let fps = fps_now;
        let duration = st.duration();
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (s, d) = (Arc::clone(&stop), Arc::clone(&done));
        let handle = std::thread::spawn(move || play_loop(st, start, width, height, tx, s, d));
        Ok(Self {
            stop,
            done,
            handle: Some(handle),
            width,
            height,
            fps,
            duration,
            start: start_pts,
        })
    }

    /// 后台线程是否已经把这一片播完
    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 起播后一直跟着文件走：播到当前末尾就等，文件长了就接着播。
/// 只有文件 10 秒没再变长，才认为这段录完了。
/// 把系统定时器精度提到 1ms。
/// Windows 默认 15.6ms，`sleep(6ms)` 实际会睡 15.6ms —— 按帧排节拍的播放器
/// 会被这个粒度直接拖掉三分之一帧率（HEVC 1080p60 只有 48 帧就是这么来的）。
#[cfg(windows)]
fn raise_timer_resolution() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeBeginPeriod(uperiod: u32) -> u32;
        }
        unsafe {
            timeBeginPeriod(1);
        }
    });
}

#[cfg(not(windows))]
fn raise_timer_resolution() {}

fn play_loop(
    mut st: Box<dyn StreamSrc>,
    start: usize,
    ow: usize,
    oh: usize,
    tx: SyncSender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
) {
    let Some(codec) = st.codec() else {
        done.store(true, Ordering::Relaxed);
        return;
    };
    let mut dec = match Decoder::new(codec) {
        Ok(d) => d,
        Err(_) => {
            done.store(true, Ordering::Relaxed);
            return;
        }
    };
    // 序列头先推一遍，别指望每段流都把 SPS/PPS 塞在关键帧里
    let cfg = st.config().to_vec();
    if !cfg.is_empty() {
        let _ = dec.push(&cfg, 0);
    }
    // 转 RGBA 单独一条线程。1080p60 是解码 14ms + 转换 3ms，串在一根线程上 17ms，
    // 比 16.7ms 的帧预算还长 —— 那就一定会越播越落后，看起来就是「卡」。
    // 拆开之后解码线程只付解码那一段，落后的时间能自己收回来。
    // 队列给两格：转换几乎总是跟得上，只有真的忙不过来才反压解码，绝不悄悄丢帧。
    let (ytx, yrx) = std::sync::mpsc::sync_channel::<Yuv>(2);
    let conv_stop = Arc::new(AtomicBool::new(false));
    let converter = {
        let conv_stop = Arc::clone(&conv_stop);
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut rgba = vec![0u8; ow * oh * 4];
            while let Ok(y) = yrx.recv() {
                if conv_stop.load(Ordering::Relaxed) {
                    break;
                }
                to_rgba_scaled(&y, &mut rgba, ow, oh);
                // 不丢帧：节拍已经在按 pts 限速，这里再丢就是白白少显示一帧。
                // 队列满只会反压解码线程，而解码线程本来就等着下一帧的时间点。
                if tx.send(rgba.clone()).is_err() {
                    break;
                }
            }
        })
    };
    let base = st.frames()[start].pts;
    let t0 = Instant::now();
    let mut i = start;
    // 文件多久不增长就判定这段录完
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
            // 按帧自己的时间戳排节拍：快就等，慢就直接送（不补帧、不积压）
            let target = Duration::from_secs_f64((fr.pts - base).max(0.0));
            let now = t0.elapsed();
            if target > now + Duration::from_millis(2) {
                std::thread::sleep(target - now - Duration::from_millis(1));
            }
            // 最后一毫秒自旋对齐：sleep 再准也有 1ms 抖动，60 帧攒下来就是肉眼可见的顿
            while t0.elapsed() < target {
                std::hint::spin_loop();
            }
            if let Ok(raw) = st.read_frame(i) {
                if let Ok(frames) = dec.push(&raw, (fr.pts * 1000.0) as i64) {
                    for y in frames {
                        let _ = ytx.send(y);
                    }
                }
            }
            i += 1;
        }
        // 追平了：还在录就等新数据，不录了就收尾
        if i >= st.frames().len() {
            if st.idle() >= IDLE_DONE {
                break;
            }
            // 轮询要密：30 帧的片子每帧只有 33ms，睡 40ms 会把节奏拖成 25 帧
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    for y in dec.flush() {
        let _ = ytx.send(y);
    }
    drop(ytx);
    conv_stop.store(true, Ordering::Relaxed);
    let _ = converter.join();
    done.store(true, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_black_and_white() {
        // 有限范围：Y=16 是黑，Y=235 是白
        let black = Yuv {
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

        let white = Yuv {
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
        let f = Yuv {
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
        let f = Yuv {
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
            out.chunks_exact(4)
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
            Err(AudioError::Unsupported(name)) => assert_eq!(name, "Opus"),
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
            matches!(r, Err(AudioError::NoTrack)),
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
            Err(AudioError::Unsupported(name)) => assert_eq!(name, "Opus"),
            _ => panic!("增强式 FourCC 音频没被认出来"),
        }
    }

    #[test]
    fn keyframe_search_picks_last_at_or_before() {
        let f = FlvFile {
            codec: Codec::Avc,
            data: Vec::new(),
            frames: vec![
                FrameRef {
                    pts: 0.0,
                    range: 0..1,
                    key: true,
                },
                FrameRef {
                    pts: 1.0,
                    range: 1..2,
                    key: false,
                },
                FrameRef {
                    pts: 2.0,
                    range: 2..3,
                    key: true,
                },
                FrameRef {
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
