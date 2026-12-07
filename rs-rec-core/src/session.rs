//! 一次"会话"的录制：从一条 HTTP 连接里连续读 FLV tag，
//! 到分段点就在关键帧处换输出文件，**不断开流**。
//!
//! 与旧的 `download_to_file` 的区别：
//! - 旧：写满时长就关连接、重新要地址、重新开文件 —— 段与段之间会丢画面
//! - 新：连接一直不断，只换文件句柄 —— 段间零丢失，且切片从关键帧开始

use crate::bili::StopReason;
use crate::flv::{
    is_aac_sequence_header, is_avc_sequence_header, is_video_keyframe, write_tag, FlvReader,
    TsFixer,
    TAG_AUDIO, TAG_SCRIPT, TAG_VIDEO,
};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// 分段阈值，全为 None 表示不切
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub max_secs: Option<f64>,
    pub max_bytes: Option<u64>,
}

impl Limits {
    pub fn is_none(&self) -> bool {
        self.max_secs.is_none() && self.max_bytes.is_none()
    }

    fn exceeded(&self, seg_elapsed_secs: f64, seg_bytes: u64) -> bool {
        self.max_secs.map(|s| seg_elapsed_secs >= s).unwrap_or(false)
            || self.max_bytes.map(|b| seg_bytes >= b).unwrap_or(false)
    }

    /// 给 HLS 模块复用同一套阈值判断
    pub fn over(&self, seg_elapsed_secs: f64, seg_bytes: u64) -> bool {
        self.exceeded(seg_elapsed_secs, seg_bytes)
    }
}

#[derive(Debug, Clone)]
pub struct SegmentInfo {
    pub path: PathBuf,
    pub bytes: u64,
    pub tags: u64,
    /// 段内首尾时间戳（秒），用来判断这一段到底覆盖了多长
    pub first_ts: f64,
    pub last_ts: f64,
    /// 这一段在**原始流**里的起始时间戳（毫秒）。
    /// 段 n 的 base + last_ts 与段 n+1 的 base 只应差一帧，差得多就是丢了数据。
    pub base_ts: u32,
}

#[derive(Debug, Clone)]
pub struct SessionOut {
    /// 这段会话用的引擎："flv" 或 "hls"
    pub engine: &'static str,
    pub segments: Vec<SegmentInfo>,
    pub total_bytes: u64,
    pub reason: StopReason,
}

/// 缓存下来、每切一段都要在新文件头上重发的东西
struct CachedTag {
    tag_type: u8,
    body: Vec<u8>,
}

/// 连上流以后一直录，直到 stop 置位 / 连接断开 / 写盘出错。
///
/// - `next_path`：每开一个新文件调用一次，调用后立刻会 create，所以同名避让能正常工作
/// - `on_progress`：节流后的进度回调，参数是（本段已写字节、本会话累计字节）
/// - `on_segment`：某一段写完关闭时立刻回调，webhook 靠它做到"文件一关就通知"
pub fn record_session<F, G, H, I>(
    client: &reqwest::blocking::Client,
    url: &str,
    limits: Limits,
    stop: &AtomicBool,
    // 原始数据模式：tag 一个字节都不改（时间戳、PreviousTagSize 全保留）
    raw: bool,
    // 直播标题一变就收尾当前段、开新段（对应官方 cuttingByTitle）
    cut_by_title: bool,
    // 取当前直播标题。只在段开头和检查点调用，不是每帧——每帧调会白抢锁
    title_of: I,
    mut next_path: F,
    mut on_progress: G,
    mut on_segment: H,
) -> Result<SessionOut, String>
where
    F: FnMut() -> PathBuf,
    G: FnMut(u64, u64),
    H: FnMut(&SegmentInfo),
    I: Fn() -> String,
{
    let resp = client
        .get(url)
        .header("Referer", "https://live.bilibili.com/")
        .header("Origin", "https://live.bilibili.com")
        .send()
        .map_err(|e| format!("连流失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("流地址返回 HTTP {}", resp.status()));
    }

    let mut reader = FlvReader::new(resp).map_err(|e| format!("读 FLV 头失败: {e}"))?;
    let flv_header = reader.header.clone();

    let mut meta: Option<CachedTag> = None;
    let mut avc_seq: Option<CachedTag> = None;
    let mut aac_seq: Option<CachedTag> = None;

    let mut file: Option<std::fs::File> = None;
    let mut cur_path = PathBuf::new();
    let mut seg_base_ts: Option<u32> = None;
    // 每段开文件的时刻。切分按墙钟算，不信流时间戳——
    // B 站某些直播间（赛事、多路拼接）时间戳会跳，拿它当依据会在头一秒就"超时"。
    let mut seg_started = Instant::now();
    let mut ts_fix = TsFixer::new();
    let mut seg_first_ts: u32 = 0;
    let mut seg_last_ts: u32 = 0;
    let mut seg_bytes: u64 = 0;
    let mut seg_tags: u64 = 0;
    let mut first_segment = true;
    // 本段开始时的标题快照。标题改了才切段，段内不改就一直是同一份
    let mut seg_title: Option<String> = None;
    // 标题检查节流：每帧去抢一次 App 锁不值得，2 秒一次足够跟上改标题的手速
    let mut last_title_check = Instant::now();

    let mut segments: Vec<SegmentInfo> = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut last_report = Instant::now();

    let reason;

    loop {
        // 点了停止就立刻收尾，不必等流自己断
        if stop.load(Ordering::Relaxed) {
            reason = StopReason::Stopped;
            break;
        }

        let fetched = if raw {
            reader.read_tag_bytes().map(|(h, b, r)| (h, b, Some(r)))
        } else {
            reader.read_tag().map(|(h, b)| (h, b, None))
        };
        let (h, body, raw_bytes) = match fetched {
            Ok(v) => v,
            // 流断在半截、或者对端关闭，都算连接结束；已写内容保留
            Err(_) => {
                reason = StopReason::StreamEnd;
                break;
            }
        };

        // 先记下重发需要的三个特殊 tag，同时判断音视频头有没有换过。
        // 换了就必须切新文件：一个 FLV 里只能有一组 SPS/PPS/AAC 头，
        // 中途换分辨率还往同一文件里写，播放器解到一半就花（官方 HandleNewHeaderRule 同语义）。
        let mut header_changed = false;
        match h.tag_type {
            TAG_SCRIPT if meta.is_none() => {
                meta = Some(CachedTag { tag_type: h.tag_type, body: body.clone() })
            }
            TAG_VIDEO if is_avc_sequence_header(&body) => {
                header_changed = avc_seq.as_ref().is_some_and(|old| old.body != body);
                avc_seq = Some(CachedTag { tag_type: h.tag_type, body: body.clone() })
            }
            TAG_AUDIO if is_aac_sequence_header(&body) => {
                header_changed = aac_seq.as_ref().is_some_and(|old| old.body != body);
                aac_seq = Some(CachedTag { tag_type: h.tag_type, body: body.clone() })
            }
            _ => {}
        }

        // 该不该在这里切？判断的是"到当前为止"的累计，所以切点 tag 会落进新文件。
        // 必须先判断再写，否则切点那个关键帧会留在旧文件尾部，新文件第一帧就不是关键帧。
        // 切段只发生在关键帧上：非关键帧切出去，新文件解不出画面。
        // 唯一不等关键帧的情况是音视频头变了——那个 tag 自己就是新段的开头。
        let mut split_now = !raw && header_changed && file.is_some();
        if !split_now && file.is_some() && h.tag_type == TAG_VIDEO && is_video_keyframe(&body) {
            if !limits.is_none() && limits.exceeded(seg_started.elapsed().as_secs_f64(), seg_bytes) {
                split_now = true;
            } else if cut_by_title
                && seg_title.is_some()
                && last_title_check.elapsed() >= Duration::from_secs(2)
            {
                last_title_check = Instant::now();
                let cur = title_of();
                split_now = seg_title.as_deref() != Some(cur.as_str());
            }
        }

        if split_now
        {
            if let Some(mut f) = file.take() {
                let _ = f.flush();
            }
            let closed = SegmentInfo {
                path: cur_path.clone(),
                bytes: seg_bytes,
                tags: seg_tags,
                first_ts: seg_first_ts as f64 / 1000.0,
                last_ts: seg_last_ts as f64 / 1000.0,
                base_ts: seg_base_ts.unwrap_or(0),
            };
            segments.push(closed.clone());
            on_segment(&closed);
            seg_base_ts = None;
            seg_bytes = 0;
            seg_tags = 0;
            on_progress(0, total_bytes);
            // 下面 file.is_none() 会开新文件并把缓存头补发出去
        }

        // 首段：流开头天然是 header → metadata → 序列头 → 关键帧，直接顺序写
        if file.is_none() {
            let p = next_path();
            let mut f = open_segment(&p, &flv_header)?;
            // 非首段才补发缓存头，首段不能重发否则会写两遍
            if !first_segment {
                write_cached(&mut f, meta.as_ref()).map_err(|e| format!("写元数据失败: {e}"))?;
                write_cached(&mut f, avc_seq.as_ref()).map_err(|e| format!("写 SPS/PPS 失败: {e}"))?;
                write_cached(&mut f, aac_seq.as_ref()).map_err(|e| format!("写 AAC 头失败: {e}"))?;
            }
            file = Some(f);
            cur_path = p;
            seg_base_ts = None;
            seg_bytes = 0;
            seg_tags = 0;
            seg_started = Instant::now();
            ts_fix.reset();
            first_segment = false;
            // 新段以这一刻的标题为基准，之后再变才切
            if cut_by_title {
                seg_title = Some(title_of());
            }
        }

        // 因换头而切段：新文件开头已经把新 header 补发过了，当前这个 header tag 不再重复写
        if split_now && header_changed {
            continue;
        }

        // 时间戳：先修跳变，再平移到段内 0 起点。
        // 原始模式下这两件事都不做——时间戳保持线上原值，这是"原始"的核心含义。
        if seg_base_ts.is_none() && h.tag_type != TAG_SCRIPT {
            seg_base_ts = Some(h.timestamp);
        }
        let rel_ts = if raw { h.timestamp } else { ts_fix.fix(h.tag_type, h.timestamp) };
        if h.tag_type != TAG_SCRIPT {
            if seg_tags == 0 {
                seg_first_ts = rel_ts;
            }
            seg_last_ts = rel_ts;
        }

        if let Some(f) = file.as_mut() {
            match &raw_bytes {
                // 原始模式：11 字节 tag header + body + PreviousTagSize 原样落盘
                Some(rb) => f.write_all(rb).map_err(|e| format!("写盘失败: {e}"))?,
                None => write_tag(f, h.tag_type, &body, rel_ts)
                    .map_err(|e| format!("写盘失败: {e}"))?,
            }
        }
        seg_bytes += (body.len() + 15) as u64;
        seg_tags += 1;
        total_bytes += (body.len() + 15) as u64;

        if last_report.elapsed() >= Duration::from_millis(500) {
            last_report = Instant::now();
            on_progress(seg_bytes, total_bytes);
        }
    }

    // 收尾：把手上这一段落盘登记
    if let Some(mut f) = file.take() {
        let _ = f.flush();
        if seg_tags > 0 {
            let closed = SegmentInfo {
                path: cur_path,
                bytes: seg_bytes,
                tags: seg_tags,
                first_ts: seg_first_ts as f64 / 1000.0,
                last_ts: seg_last_ts as f64 / 1000.0,
                base_ts: seg_base_ts.unwrap_or(0),
            };
            segments.push(closed.clone());
            on_segment(&closed);
        }
    }
    on_progress(seg_bytes, total_bytes);

    Ok(SessionOut { engine: "flv", segments, total_bytes, reason })
}

fn open_segment(path: &PathBuf, flv_header: &[u8]) -> Result<std::fs::File, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败: {e}"))?;
    }
    let mut f = std::fs::File::create(path).map_err(|e| format!("建文件失败: {e}"))?;
    f.write_all(flv_header)
        .map_err(|e| format!("写 FLV 头失败: {e}"))?;
    Ok(f)
}

fn write_cached(f: &mut std::fs::File, t: Option<&CachedTag>) -> io::Result<()> {
    if let Some(t) = t {
        // 重发的元数据/序列头时间戳一律归 0
        write_tag(f, t.tag_type, &t.body, 0)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_tag_is_shifted_to_zero() {
        let mut f = TsFixer::new();
        assert_eq!(f.fix(TAG_VIDEO, 123_456), 0, "每段第一帧必须落到 0");
        assert_eq!(f.fix(TAG_VIDEO, 123_489), 33, "之后按真实帧间隔推进");
        assert_eq!(f.fix(TAG_AUDIO, 123_511), 55, "音频共用同一偏移");
    }

    #[test]
    fn backward_jump_is_reanchored_without_going_back() {
        let mut f = TsFixer::new();
        assert_eq!(f.fix(TAG_VIDEO, 100_000), 0);
        assert_eq!(f.fix(TAG_VIDEO, 100_033), 33);
        // 时间戳倒回 2000（赛事/拼接流常见）：输出不能倒退，要接到 target=66 上
        assert_eq!(f.fix(TAG_VIDEO, 2_000), 66);
        assert_eq!(f.fix(TAG_VIDEO, 2_033), 99, "接上之后继续按新偏移推进");
    }

    #[test]
    fn identical_timestamps_stay_strictly_increasing() {
        let mut f = TsFixer::new();
        assert_eq!(f.fix(TAG_AUDIO, 0), 0);
        assert_eq!(f.fix(TAG_AUDIO, 22), 22);
        // 撞车只能补 1ms，否则 muxer 会报 non monotonically increasing dts
        assert_eq!(f.fix(TAG_AUDIO, 22), 23);
        assert_eq!(f.fix(TAG_AUDIO, 22), 24);
    }

    #[test]
    fn script_tag_is_ignored_and_advances_nothing() {
        let mut f = TsFixer::new();
        assert_eq!(f.fix(TAG_SCRIPT, 0), 0);
        assert_eq!(f.fix(TAG_SCRIPT, 999), 0);
        // script 不该占掉「首帧」，第一条音视频仍然平移到自己 0
        assert_eq!(f.fix(TAG_VIDEO, 50_000), 0);
    }

    #[test]
    fn normal_stream_does_not_drift() {
        let mut f = TsFixer::new();
        let base = 1_000_000u32;
        for i in 0..1000u32 {
            let want = i * 33;
            assert_eq!(f.fix(TAG_VIDEO, base + i * 33), want, "第 {i} 帧不该漂移");
        }
    }

    /// 起一个假 HTTP 服务，把给定的 FLV 字节一次性吐完（Connection: close）
    fn serve_flv(bytes: Vec<u8>) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                use std::io::{Read as _, Write as _};
                // 先把请求头读干净：不读就写响应，hyper 会判 UnexpectedMessage
                let mut buf = [0u8; 512];
                let mut head = Vec::new();
                loop {
                    match s.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            head.extend_from_slice(&buf[..n]);
                            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = s.write_all(&bytes);
            }
        });
        format!("http://{}/live.flv", addr)
    }

    #[test]
    fn header_change_starts_a_new_segment() {
        let dir = std::env::temp_dir().join(format!("rsses_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 一段流里换 SPS/PPS：头(A) → 关键帧 → 头(B，内容不同) → 关键帧
        let mut src = Vec::new();
        src.extend_from_slice(b"FLV");
        src.push(1);
        src.push(0x05);
        src.extend_from_slice(&9u32.to_be_bytes());
        src.extend_from_slice(&0u32.to_be_bytes());
        let hdr_a: [u8; 6] = [0x17, 0x00, 0x00, 0x00, 0x00, 0xAA];
        let hdr_b: [u8; 6] = [0x17, 0x00, 0x00, 0x00, 0x00, 0xBB];
        write_tag(&mut src, TAG_VIDEO, &hdr_a, 0).unwrap();
        write_tag(&mut src, TAG_VIDEO, &[0x17, 0x01, 0x00, 0x11], 40).unwrap();
        write_tag(&mut src, TAG_VIDEO, &hdr_b, 80).unwrap();
        write_tag(&mut src, TAG_VIDEO, &[0x17, 0x01, 0x00, 0x22], 120).unwrap();

        let url = serve_flv(src);
        let mut idx = 0;
        let out = record_session(
            &reqwest::blocking::Client::new(),
            &url,
            Limits::default(),
            &AtomicBool::new(false),
            false,
            false,
            || String::new(),
            || {
                idx += 1;
                dir.join(format!("seg-{idx}.flv"))
            },
            |_, _| {},
            |_| {},
        )
        .expect("录制应当成功");

        assert_eq!(out.segments.len(), 2, "换头必须切成两个文件");
        let second = std::fs::read(&out.segments[1].path).unwrap();
        assert!(
            second.windows(6).any(|w| w == &hdr_b[..]),
            "新文件开头应带新的 SPS/PPS"
        );
        assert!(
            !second.windows(6).any(|w| w == &hdr_a[..]),
            "新文件里不该再出现旧 SPS/PPS"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
