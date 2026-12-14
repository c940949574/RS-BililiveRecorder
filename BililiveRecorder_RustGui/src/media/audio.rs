use super::*;
use std::path::Path;
use std::time::{Duration, Instant};

/// AAC 采样率索引表（AudioSpecificConfig 里的 4 bit）
pub const AAC_RATES: [u32; 16] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350, 0, 0,
    0,
];

/// FLV 里的 AAC 音轨：拼成 ADTS，symphonia 能直接当 .aac 读
#[allow(dead_code)] // 整段解码入口只给测试/回归示例用，bin 里走流式音轨
pub struct MediaAudioTrack {
    /// 带 ADTS 头的完整码流
    pub adts: Vec<u8>,
    /// 每一帧的 PTS（秒），与 ADTS 里的帧一一对应
    pub stamps: Vec<f64>,
    pub rate: u32,
    pub channels: u32,
}

/// 音轨解析失败的原因。区分开是为了：没音轨就别白起 ffmpeg，
/// 非 AAC（Opus/MP3/Nellymoser…）才真的需要 ffmpeg 兜底。
#[allow(dead_code)] // 同上：整段解码入口的返回类型
#[derive(Debug)]
pub enum MediaAudioError {
    /// 文件里根本没有音轨（纯视频录制）
    NoTrack,
    /// 有音轨，但不是纯 Rust 能解的 AAC
    Unsupported(&'static str),
    /// 读文件、配置损坏之类
    Other(String),
}

impl std::fmt::Display for MediaAudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaAudioError::NoTrack => write!(f, "文件里没有音轨"),
            MediaAudioError::Unsupported(n) => write!(f, "音轨是 {n}，纯 Rust 只解 AAC"),
            MediaAudioError::Other(e) => write!(f, "{e}"),
        }
    }
}

/// FLV SoundFormat 的人类可读名字（规范值，13 是 B 站扩展的 Opus）
pub fn sound_format_name(fmt: u8) -> &'static str {
    match fmt {
        0 | 3 => "PCM",
        1 => "ADPCM",
        2 | 14 => "MP3",
        4..=6 => "Nellymoser",
        7 | 8 => "G.711",
        10 => "AAC",
        11 => "Speex",
        13 => "Opus",
        _ => "未知音频格式",
    }
}

/// 增强式 FLV 的音频四字符码（B 站目前只用在视频上，这里防一手）
pub fn fourcc_audio_name(fourcc: &[u8]) -> &'static str {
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
#[allow(dead_code)] // 保留整段解码入口，测试用它核对流式音轨的结果
pub fn load_audio(path: &Path) -> Result<MediaAudioTrack, MediaAudioError> {
    let bytes = std::fs::read(path)
        .map_err(|e| MediaAudioError::Other(format!("读不了 {}：{e}", path.display())))?;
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
        return Err(MediaAudioError::NoTrack);
    }
    // 只要出现过非 AAC 音轨，就交给 ffmpeg（Opus/FLAC 等）
    if let Some(name) = other_name {
        return Err(MediaAudioError::Unsupported(name));
    }
    let asc = asc.ok_or_else(|| MediaAudioError::Other("没有 AAC 音频配置".into()))?;
    let (rate, channels, object_type, sfi) = parse_asc(&asc).map_err(MediaAudioError::Other)?;
    if parts.is_empty() {
        return Err(MediaAudioError::Other("没有 AAC 音频帧".into()));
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
        return Err(MediaAudioError::Other("拼出来的 ADTS 头不对".into()));
    }
    Ok(MediaAudioTrack {
        adts,
        stamps,
        rate,
        channels,
    })
}

/// AudioSpecificConfig：5 bit 类型 + 4 bit 采样率索引 + 4 bit 声道数
pub fn parse_asc(asc: &[u8]) -> Result<(u32, u32, u8, u8), String> {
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
pub fn adts_header(frame_len: usize, profile: u8, sfi: u8, channels: u32) -> [u8; 7] {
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
/// 跟 [`MediaFlvStream`] 一个思路：每次 [`poll`](Self::poll) 只处理新写完的完整 tag，
/// 把 ADTS 码流追加给调用方，正在录的文件因此也能边写边听。
pub struct MediaAudioStream {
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

impl MediaAudioStream {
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
            let h = MediaTagHead::parse(&hb);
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
                            if ts >= min_ts - 1e-3
                                && let Some(asc) = &self.asc
                                && let Ok((_, _, profile, sfi)) = parse_asc(asc)
                            {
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

/// 音频源的统一接口：FLV 和 fMP4 都往同一条 symphonia 路径喂 ADTS 字节流。
pub trait MediaAudioSrc: Send {
    fn poll(&mut self, out: &mut Vec<u8>, min_ts: f64) -> Result<usize, String>;
    fn idle(&self) -> Duration;
    fn rate(&self) -> u32;
    fn channels(&self) -> u32;
    fn other(&self) -> Option<&'static str>;
    fn saw_audio(&self) -> bool;
}

impl MediaAudioSrc for MediaAudioStream {
    fn poll(&mut self, out: &mut Vec<u8>, min_ts: f64) -> Result<usize, String> {
        MediaAudioStream::poll(self, out, min_ts)
    }
    fn idle(&self) -> Duration {
        MediaAudioStream::idle(self)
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
pub struct MediaMp4AudioStream {
    st: MediaMp4Stream,
    sent: usize,
    pub rate: u32,
    pub channels: u32,
    pub other: Option<&'static str>,
    pub saw_audio: bool,
}

#[allow(dead_code)] // rate/channels 等是给测试对参数的，播放路径不读
impl MediaMp4AudioStream {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let mut st = MediaMp4Stream::open(path)?;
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

impl MediaAudioSrc for MediaMp4AudioStream {
    fn poll(&mut self, out: &mut Vec<u8>, min_ts: f64) -> Result<usize, String> {
        MediaMp4AudioStream::poll(self, out, min_ts)
    }
    fn idle(&self) -> Duration {
        MediaMp4AudioStream::idle(self)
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
pub fn open_audio(path: &Path) -> Result<Box<dyn MediaAudioSrc>, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("打不开 {}：{e}", path.display()))?;
    let mut head = [0u8; 8];
    read_some(&mut f, 0, &mut head).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
    drop(f);
    if &head[0..3] == b"FLV" {
        Ok(Box::new(MediaAudioStream::open(path)?))
    } else {
        Ok(Box::new(MediaMp4AudioStream::open(path)?))
    }
}
