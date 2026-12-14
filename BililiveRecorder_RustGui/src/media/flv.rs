use super::*;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 解析好的一个 FLV 文件
#[allow(dead_code)] // 整文件索引版只给测试/回归对比用，播放走 MediaFlvStream
pub struct MediaFlvFile {
    pub codec: MediaCodec,
    /// 重拼后的码流：AVC/HEVC 是 Annex-B（带起始码），AV1 是原样的 OBU
    pub data: Vec<u8>,
    pub frames: Vec<MediaFrameRef>,
    pub width: usize,
    pub height: usize,
    pub duration: f64,
    pub fps: f64,
}

#[allow(dead_code)] // 整文件索引版的查询方法，只给测试用
impl MediaFlvFile {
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
pub struct MediaTagHead {
    pub tag_type: u8,
    pub data_size: u32,
    pub timestamp: u32,
}

impl MediaTagHead {
    pub fn parse(b: &[u8]) -> Self {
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
pub struct MediaDiskFrame {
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
pub struct MediaFlvStream {
    file: std::fs::File,
    #[allow(dead_code)] // 只为报错信息与调试留着，逻辑上不读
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
    pub codec: Option<MediaCodec>,
    /// 解码器初始化数据（AVC/HEVC 是 Annex-B 参数集，AV1 空）
    pub config: Vec<u8>,
    pub frames: Vec<MediaDiskFrame>,
    /// 第一个视频帧的原始时间戳。B 站直播流的 FLV 时间戳不保证从 0 起
    /// （实测有从 33201 秒开始的），索引里的 pts 一律减掉它：
    /// 否则「起播位置」「拖动到第几秒」都会算到那个大数字上去。
    base_pts: Option<f64>,
}

impl MediaFlvStream {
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
            base_pts: None,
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
            let h = MediaTagHead::parse(&hb);
            let total = 11u64 + h.data_size as u64 + 4;
            if self.pos + total > len {
                break; // 半截 tag，等文件再长长
            }
            if h.tag_type == 9 && h.data_size >= 5 {
                let b = self.bytes_at(self.pos + 11, 5)?;
                let is_ex = b[0] & 0x80 != 0;
                let (c, ptype, at, frame_type) = if is_ex {
                    let c = match &b[1..5] {
                        b"hvc1" | b"hev1" => MediaCodec::Hevc,
                        b"av01" => MediaCodec::Av1,
                        b"avc1" => MediaCodec::Avc,
                        _ => {
                            self.pos += total;
                            continue;
                        }
                    };
                    (c, b[0] & 0x0F, 5usize, (b[0] >> 4) & 0x07)
                } else {
                    let c = match b[0] & 0x0F {
                        7 => MediaCodec::Avc,
                        12 => MediaCodec::Hevc,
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
                        if c == MediaCodec::Av1 {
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
                            // 时间轴归零：后面所有位置计算都按「相对第一个视频帧」的秒数
                            let base = *self.base_pts.get_or_insert(ts);
                            self.frames.push(MediaDiskFrame {
                                pts: (ts - base).max(0.0),
                                key: frame_type == 1,
                                off: self.pos + 11 + skip as u64,
                                len: h.data_size - skip as u32,
                                raw: c == MediaCodec::Av1,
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
        let mut dec = MediaDecoder::new(codec)?;
        if !self.config.is_empty() {
            let _ = dec.push(&self.config, 0);
        }
        // H.265 要等下一帧开始才结束上一帧，推一帧往往还拿不到画面，推三帧再说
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

/// 从文件指定偏移读满 buf；文件不够长时返回实际读到的字节数
pub fn read_some(f: &mut std::fs::File, off: u64, buf: &mut [u8]) -> std::io::Result<usize> {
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

/// 读一个 FLV，建立帧索引。顺带解第一帧拿到宽高。
/// 内部走 [`MediaFlvStream`]，和边录边播共用同一套解析逻辑，不再各写一份。
#[allow(dead_code)] // 只给测试与 examples 用
pub fn load(path: &Path) -> Result<MediaFlvFile, String> {
    let mut st = MediaFlvStream::open(path)?;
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
        frames.push(MediaFrameRef {
            pts: st.frames[i].pts,
            range: start..data.len(),
            key: st.frames[i].key,
        });
    }
    let (width, height) = st.probe_size()?;
    let duration = st.duration();
    let fps = st.fps();
    Ok(MediaFlvFile {
        codec,
        data,
        frames,
        width,
        height,
        duration,
        fps,
    })
}

pub fn annex_b_to_end(src: &[u8], out: &mut Vec<u8>) -> usize {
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

pub fn config_to_annex_b(codec: MediaCodec, rec: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    match codec {
        MediaCodec::Avc => {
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
        MediaCodec::Hevc => {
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
        MediaCodec::Av1 => {}
    }
    out
}

// ---------------------------------------------------------------- 颜色转换
