//! 一次"会话"的录制：从一条 HTTP 连接里连续读 FLV tag，
//! 到分段点就在关键帧处换输出文件，**不断开流**。
//!
//! 与旧的 `download_to_file` 的区别：
//! - 旧：写满时长就关连接、重新要地址、重新开文件 —— 段与段之间会丢画面
//! - 新：连接一直不断，只换文件句柄 —— 段间零丢失，且切片从关键帧开始

use crate::bili::StopReason;
use crate::flv::{
    has_annexb_sps_pps, is_aac_sequence_header, is_video_keyframe, is_video_sequence_header,
    write_tag, FlvReader, TsFixer, TAG_AUDIO, TAG_SCRIPT, TAG_VIDEO,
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
        self.max_secs
            .map(|s| seg_elapsed_secs >= s)
            .unwrap_or(false)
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

/// 录制时写进 `onMetaData` 的房间信息。
///
/// 对应 C# `StandardRecordTask.Writer_BeforeScriptTagWrite`：默认（`flvWriteMetadata=true`）
/// 把主播名、直播标题、分区、录制时间等塞进元数据，播放器和归档工具都能直接读到；
/// 关掉这个开关就保持源站元数据原样，一个字节都不改。
#[derive(Debug, Clone, Default)]
pub struct MetaInfo {
    pub title: String,
    pub anchor: String,
    pub room_id: i64,
    pub area: String,
    /// 拉流地址里的主机名，写进 Comment 方便回溯当时用的 CDN
    pub stream_host: String,
}

/// 北京时间 ISO8601（秒级）：`2026-12-07T14:33:36+08:00`
fn iso_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let local = secs + 8 * 3600;
    let days = local / 86_400;
    let rem = local % 86_400;
    let (y, m, d) = crate::tpl::civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+08:00",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 覆盖已有键、没有就追加——和 C# 那边 `value["Title"] = ...` 一致
fn set_kv(kv: &mut Vec<(String, crate::amf::Value)>, key: &str, val: crate::amf::Value) {
    if let Some(slot) = kv.iter_mut().find(|(k, _)| k == key) {
        slot.1 = val;
    } else {
        kv.push((key.to_string(), val));
    }
}

impl MetaInfo {
    /// 改写一份 script tag body。解析失败就原样返回：
    /// 宁可少写几个字段，也不能把整段元数据弄丢（播放器靠它取时长）。
    pub fn inject(&self, body: &[u8]) -> Vec<u8> {
        use crate::amf::Value;
        let mut root = match crate::amf::parse_metadata(body) {
            Some(v) => v,
            None => return body.to_vec(),
        };
        let kv = match &mut root {
            Value::EcmaArray(kv) | Value::Object(kv) => kv,
            _ => return body.to_vec(),
        };
        let now = iso_now();
        set_kv(kv, "Title", Value::String(self.title.clone()));
        set_kv(
            kv,
            "Artist",
            Value::String(format!("{} ({})", self.anchor, self.room_id)),
        );
        set_kv(
            kv,
            "Comment",
            Value::String(format!(
                "mikufans直播间 {} 的直播录像\n主播名: {}\n直播标题: {}\n直播分区: {}\n录制时间: {}\n直播服务器:\n{}\n\n使用 RS录播姬 录制",
                self.room_id, self.anchor, self.title, self.area, now, self.stream_host
            )),
        );
        set_kv(
            kv,
            "BililiveRecorder",
            Value::EcmaArray(vec![
                ("RecordedBy".into(), Value::String("RS录播姬 (Rust)".into())),
                (
                    "RecordedFrom".into(),
                    Value::String(self.stream_host.clone()),
                ),
                (
                    "RecorderVersion".into(),
                    Value::String(env!("CARGO_PKG_VERSION").into()),
                ),
                ("StartTime".into(), Value::Date(unix_ms() as f64, 0)),
                ("RoomId".into(), Value::String(self.room_id.to_string())),
                ("Name".into(), Value::String(self.anchor.clone())),
                ("StreamTitle".into(), Value::String(self.title.clone())),
                ("Area".into(), Value::String(self.area.clone())),
            ]),
        );

        let mut out = Vec::with_capacity(body.len() + 1024);
        if crate::amf::encode_metadata(&mut out, &root).is_err() {
            return body.to_vec();
        }
        out
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
    // 手动切片请求：置位后落到下一个关键帧才切（GUI 的「切片」按钮）
    split_req: &AtomicBool,
    // 原始数据模式：tag 一个字节都不改（时间戳、PreviousTagSize 全保留）
    raw: bool,
    // 直播标题一变就收尾当前段、开新段（对应官方 cuttingByTitle）
    cut_by_title: bool,
    // 往 onMetaData 注入房间信息；None = flvWriteMetadata 关掉了，保持源站元数据原样
    meta_info: Option<&MetaInfo>,
    // flvProcessorSplitOnScriptTag：收到与首份不同的 script tag 时也切段
    split_on_script_tag: bool,
    // flvProcessorDisableSplitOnH264AnnexB：识别出 Annex-B 流后，不再因序列头变化切段
    disable_split_on_h264_annexb: bool,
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
    // 首份 script tag 的**原始**字节，用来判断后续 script tag 是否换了内容
    let mut meta_raw: Option<Vec<u8>> = None;
    // 视频序列头（AVC 的 SPS/PPS 或 HEVC 的 hvcC）。切段时要把这份补到新文件开头，
    // 否则新文件从裸关键帧开始，播放器建不起解码器。
    let mut video_seq: Option<CachedTag> = None;
    let mut aac_seq: Option<CachedTag> = None;
    // Annex-B 识别：连续命中次数，够了就锁定为「不再因 header 切段」
    let mut annexb_hits: u32 = 0;
    let mut annexb_locked = false;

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
        let mut script_changed = false;
        match h.tag_type {
            TAG_SCRIPT if meta.is_none() => {
                meta_raw = Some(body.clone());
                let injected = match meta_info {
                    Some(mi) => mi.inject(&body),
                    None => body.clone(),
                };
                meta = Some(CachedTag {
                    tag_type: h.tag_type,
                    body: injected,
                })
            }
            // 第二份及以后的 script tag：官方 SplitOnScriptTag 打开时按新元数据切段。
            // 比较的是**原始** body——注入过的和源站本来就不同，拿它比会一直误判。
            TAG_SCRIPT => {
                if meta_raw.as_deref() != Some(body.as_slice()) {
                    meta_raw = Some(body.clone());
                    // 缓存也换新的：切段后新文件开头补发的应当是最新元数据
                    let injected = match meta_info {
                        Some(mi) => mi.inject(&body),
                        None => body.clone(),
                    };
                    meta = Some(CachedTag {
                        tag_type: h.tag_type,
                        body: injected,
                    });
                    script_changed = true;
                }
            }
            TAG_VIDEO if is_video_sequence_header(&body) => {
                header_changed = video_seq.as_ref().is_some_and(|old| old.body != body);
                video_seq = Some(CachedTag {
                    tag_type: h.tag_type,
                    body: body.clone(),
                })
            }
            TAG_AUDIO if is_aac_sequence_header(&body) => {
                header_changed = aac_seq.as_ref().is_some_and(|old| old.body != body);
                aac_seq = Some(CachedTag {
                    tag_type: h.tag_type,
                    body: body.clone(),
                })
            }
            _ => {}
        }

        // Annex-B 检测（官方 HandleNewHeaderRule）：连着两帧关键帧里都带 SPS+PPS 的
        // 裸流基本可以断定是 Annex-B，这种流会周期性重发同样的头，切段只会把文件切碎，
        // 所以识别出来之后彻底不再因 header 变化切段。
        if disable_split_on_h264_annexb
            && !annexb_locked
            && h.tag_type == TAG_VIDEO
            && is_video_keyframe(&body)
        {
            if has_annexb_sps_pps(&body) {
                annexb_hits += 1;
                if annexb_hits >= 2 {
                    annexb_locked = true;
                }
            }
        }

        let header_split = header_changed && !annexb_locked;

        // 该不该在这里切？判断的是"到当前为止"的累计，所以切点 tag 会落进新文件。
        // 必须先判断再写，否则切点那个关键帧会留在旧文件尾部，新文件第一帧就不是关键帧。
        // 切段只发生在关键帧上：非关键帧切出去，新文件解不出画面。
        // 唯一不等关键帧的情况是音视频头变了——那个 tag 自己就是新段的开头。
        let mut split_now = !raw && header_split && file.is_some();
        if !split_now && split_on_script_tag && script_changed && file.is_some() {
            split_now = true;
        }
        if !split_now && file.is_some() && h.tag_type == TAG_VIDEO && is_video_keyframe(&body) {
            // 手动切片优先：用户点了「切片」就在这里落地，落完把请求清掉，
            // 否则后面每个关键帧都会切一次
            if split_req.swap(false, std::sync::atomic::Ordering::Relaxed) {
                split_now = true;
            } else if !limits.is_none()
                && limits.exceeded(seg_started.elapsed().as_secs_f64(), seg_bytes)
            {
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

        if split_now {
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
                write_cached(&mut f, video_seq.as_ref())
                    .map_err(|e| format!("写视频序列头失败: {e}"))?;
                write_cached(&mut f, aac_seq.as_ref())
                    .map_err(|e| format!("写 AAC 头失败: {e}"))?;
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

        // 因换头而切段：新文件开头已经把新 header 补发过了，当前这个 header tag 不再重复写。
        // script 同理——新文件开头补发的是刚刚换上的新元数据，再写一遍就成了两份。
        if split_now && (header_changed || script_changed) {
            continue;
        }

        // 时间戳：先修跳变，再平移到段内 0 起点。
        // 原始模式下这两件事都不做——时间戳保持线上原值，这是"原始"的核心含义。
        if seg_base_ts.is_none() && h.tag_type != TAG_SCRIPT {
            seg_base_ts = Some(h.timestamp);
        }
        let rel_ts = if raw {
            h.timestamp
        } else {
            ts_fix.fix(h.tag_type, h.timestamp)
        };
        if h.tag_type != TAG_SCRIPT {
            if seg_tags == 0 {
                seg_first_ts = rel_ts;
            }
            seg_last_ts = rel_ts;
        }

        // 注入只针对 script tag，且原始数据模式不动（那是「一个字节都不改」的承诺）。
        // 首段是顺序透传，不经过缓存，所以必须在写盘这一层再注入一次。
        let injected = if h.tag_type == TAG_SCRIPT && raw_bytes.is_none() {
            meta_info.map(|mi| mi.inject(&body))
        } else {
            None
        };
        let body: &[u8] = injected.as_deref().unwrap_or(&body);

        if let Some(f) = file.as_mut() {
            match &raw_bytes {
                // 原始模式：11 字节 tag header + body + PreviousTagSize 原样落盘
                Some(rb) => f.write_all(rb).map_err(|e| format!("写盘失败: {e}"))?,
                None => {
                    write_tag(f, h.tag_type, &body, rel_ts).map_err(|e| format!("写盘失败: {e}"))?
                }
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

    Ok(SessionOut {
        engine: "flv",
        segments,
        total_bytes,
        reason,
    })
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

    /// flvWriteMetadata 打开时：原有字段保留、房间字段被写入/覆盖
    #[test]
    fn metadata_injection_writes_room_fields() {
        let mut body = Vec::new();
        crate::amf::encode_metadata(
            &mut body,
            &crate::amf::Value::EcmaArray(vec![
                ("duration".into(), crate::amf::Value::Number(12.0)),
                ("Title".into(), crate::amf::Value::String("旧标题".into())),
            ]),
        )
        .unwrap();

        let mi = MetaInfo {
            title: "新标题".into(),
            anchor: "主播名".into(),
            room_id: 26481217,
            area: "虚拟主播·日常".into(),
            stream_host: "cdn.example.com".into(),
        };
        let out = mi.inject(&body);
        assert!(out.len() > body.len(), "注入后应变大");

        let crate::amf::Value::EcmaArray(kv) = crate::amf::parse_metadata(&out).unwrap() else {
            panic!("应当还是 ECMA 数组");
        };
        let get = |k: &str| {
            kv.iter()
                .find(|(kk, _)| kk == k)
                .map(|(_, v)| v.clone())
                .unwrap_or(crate::amf::Value::Null)
        };
        // 源站字段不能丢：播放器靠 duration 显示时长
        assert!(matches!(get("duration"), crate::amf::Value::Number(n) if n == 12.0));
        // Title 被覆盖而不是重复追加
        assert_eq!(kv.iter().filter(|(k, _)| k == "Title").count(), 1);
        match get("Title") {
            crate::amf::Value::String(s) => assert_eq!(s, "新标题"),
            v => panic!("Title 类型不对: {v:?}"),
        }
        match get("Artist") {
            crate::amf::Value::String(s) => assert_eq!(s, "主播名 (26481217)"),
            v => panic!("Artist 类型不对: {v:?}"),
        }
        match get("Comment") {
            crate::amf::Value::String(s) => {
                assert!(s.contains("26481217"));
                assert!(s.contains("主播名"));
                assert!(s.contains("虚拟主播·日常"));
                assert!(s.contains("cdn.example.com"));
            }
            v => panic!("Comment 类型不对: {v:?}"),
        }
        assert!(matches!(
            get("BililiveRecorder"),
            crate::amf::Value::EcmaArray(_)
        ));
    }

    /// 关掉开关时走的路径：不给 MetaInfo，body 原封不动
    #[test]
    fn metadata_injection_leaves_garbage_untouched() {
        let mi = MetaInfo {
            title: "t".into(),
            anchor: "a".into(),
            room_id: 1,
            area: String::new(),
            stream_host: String::new(),
        };
        let junk = b"\x00\x01\x02 not a script tag".to_vec();
        assert_eq!(mi.inject(&junk), junk, "解析不了必须原样返回");
    }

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

    /// 端到端：走真实 record_session，确认注入的信息确实落进了磁盘上的文件
    #[test]
    fn record_session_writes_injected_metadata() {
        let dir = std::env::temp_dir().join(format!("rsses_meta_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut meta_body = Vec::new();
        crate::amf::encode_metadata(
            &mut meta_body,
            &crate::amf::Value::EcmaArray(vec![(
                "duration".into(),
                crate::amf::Value::Number(0.0),
            )]),
        )
        .unwrap();

        let mut src = Vec::new();
        src.extend_from_slice(b"FLV");
        src.push(1);
        src.push(0x05);
        src.extend_from_slice(&9u32.to_be_bytes());
        src.extend_from_slice(&0u32.to_be_bytes());
        write_tag(&mut src, TAG_SCRIPT, &meta_body, 0).unwrap();
        write_tag(
            &mut src,
            TAG_VIDEO,
            &[0x17, 0x00, 0x00, 0x00, 0x00, 0xAA],
            0,
        )
        .unwrap();
        write_tag(&mut src, TAG_VIDEO, &[0x17, 0x01, 0x00, 0x11], 40).unwrap();

        let url = serve_flv(src);
        let out = record_session(
            &reqwest::blocking::Client::new(),
            &url,
            Limits::default(),
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            false,
            false,
            Some(&MetaInfo {
                title: "测试标题".into(),
                anchor: "测试主播".into(),
                room_id: 12345,
                area: "网游·测试".into(),
                stream_host: "cdn.test".into(),
            }),
            false,
            false,
            || String::new(),
            || dir.join("meta.flv"),
            |_, _| {},
            |_| {},
        )
        .expect("录制应当成功");

        let bytes = std::fs::read(&out.segments[0].path).unwrap();
        // 从 FLV 头后第一个 tag（偏移 13）开始逐个走，找 type=18 的 script tag
        let mut p = 13usize;
        let mut body: Option<&[u8]> = None;
        while p + 11 <= bytes.len() {
            let t = bytes[p];
            let size = u32::from_be_bytes([0, bytes[p + 1], bytes[p + 2], bytes[p + 3]]) as usize;
            if p + 11 + size > bytes.len() {
                break;
            }
            if t == TAG_SCRIPT {
                body = Some(&bytes[p + 11..p + 11 + size]);
                break;
            }
            p += 11 + size + 4;
        }
        let body = body.expect("输出里应当有 script tag");
        let crate::amf::Value::EcmaArray(kv) = crate::amf::parse_metadata(body).unwrap() else {
            panic!("元数据应当是 ECMA 数组");
        };
        let title = kv
            .iter()
            .find(|(k, _)| k == "Title")
            .map(|(_, v)| v.clone())
            .expect("必须注入 Title");
        match title {
            crate::amf::Value::String(s) => assert_eq!(s, "测试标题"),
            v => panic!("Title 类型不对: {v:?}"),
        }
    }

    /// flvProcessorSplitOnScriptTag：第二份内容不同的 script tag 要切出新文件
    #[test]
    fn split_on_script_tag_starts_a_new_segment() {
        let dir = std::env::temp_dir().join(format!("rsses_script_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let enc = |dur: f64| {
            let mut b = Vec::new();
            crate::amf::encode_metadata(
                &mut b,
                &crate::amf::Value::EcmaArray(vec![(
                    "duration".into(),
                    crate::amf::Value::Number(dur),
                )]),
            )
            .unwrap();
            b
        };

        let mut src = Vec::new();
        src.extend_from_slice(b"FLV");
        src.push(1);
        src.push(0x05);
        src.extend_from_slice(&9u32.to_be_bytes());
        src.extend_from_slice(&0u32.to_be_bytes());
        write_tag(&mut src, TAG_SCRIPT, &enc(0.0), 0).unwrap();
        write_tag(
            &mut src,
            TAG_VIDEO,
            &[0x17, 0x00, 0x00, 0x00, 0x00, 0xAA],
            0,
        )
        .unwrap();
        write_tag(&mut src, TAG_VIDEO, &[0x17, 0x01, 0x00, 0x11], 40).unwrap();
        write_tag(&mut src, TAG_SCRIPT, &enc(5.0), 60).unwrap();
        write_tag(&mut src, TAG_VIDEO, &[0x17, 0x01, 0x00, 0x22], 80).unwrap();

        let run = |split_script: bool| {
            let url = serve_flv(src.clone());
            let mut idx = 0;
            record_session(
                &reqwest::blocking::Client::new(),
                &url,
                Limits::default(),
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                false,
                false,
                None,
                split_script,
                false,
                || String::new(),
                || {
                    idx += 1;
                    dir.join(format!("sc-{}-{}.flv", split_script as u8, idx))
                },
                |_, _| {},
                |_| {},
            )
            .expect("录制应当成功")
        };

        assert_eq!(run(false).segments.len(), 1, "开关关着不该因为新元数据切段");
        assert_eq!(run(true).segments.len(), 2, "开关打开应当切出一段");
    }

    /// flvProcessorDisableSplitOnH264AnnexB：识别出 Annex-B 后不再按序列头切段
    #[test]
    fn annexb_detection_disables_header_splitting() {
        let dir = std::env::temp_dir().join(format!("rsses_annexb_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 关键帧里自带 SPS(0x67)/PPS(0x68)：连着两帧就能判定成 Annex-B
        let annexb_key: Vec<u8> = vec![
            0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x67, 0x00, 0x00, 0x00, 0x01, 0x68,
            0x00,
        ];
        let mut annexb_key2 = annexb_key.clone();
        annexb_key2.push(0x22);

        let hdr_a: [u8; 6] = [0x17, 0x00, 0x00, 0x00, 0x00, 0xAA];
        let hdr_b: [u8; 6] = [0x17, 0x00, 0x00, 0x00, 0x00, 0xBB];

        let mut src = Vec::new();
        src.extend_from_slice(b"FLV");
        src.push(1);
        src.push(0x05);
        src.extend_from_slice(&9u32.to_be_bytes());
        src.extend_from_slice(&0u32.to_be_bytes());
        write_tag(&mut src, TAG_VIDEO, &annexb_key, 0).unwrap();
        write_tag(&mut src, TAG_VIDEO, &annexb_key2, 40).unwrap();
        // 之后序列头变了：默认逻辑会切段
        write_tag(&mut src, TAG_VIDEO, &hdr_a, 80).unwrap();
        write_tag(&mut src, TAG_VIDEO, &hdr_b, 120).unwrap();
        write_tag(&mut src, TAG_VIDEO, &[0x17, 0x01, 0x00, 0x11], 160).unwrap();

        let run = |disable: bool| {
            let url = serve_flv(src.clone());
            let mut idx = 0;
            record_session(
                &reqwest::blocking::Client::new(),
                &url,
                Limits::default(),
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                false,
                false,
                None,
                false,
                disable,
                || String::new(),
                || {
                    idx += 1;
                    dir.join(format!("ab-{}-{}.flv", disable as u8, idx))
                },
                |_, _| {},
                |_| {},
            )
            .expect("录制应当成功")
        };

        assert_eq!(run(false).segments.len(), 2, "开关关着：序列头变化仍然切段");
        assert_eq!(
            run(true).segments.len(),
            1,
            "开关打开：判定成 Annex-B 后不应再切段"
        );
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
            &AtomicBool::new(false),
            false,
            false,
            None,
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

    /// HEVC 切片后，新文件开头必须补上 hvcC。
    ///
    /// 这是 2026-12-13 双吉堡堡三片黑屏的根因回归：
    /// 序列头判定只认 AVC（CodecID 7）时，HEVC 的 `0x1C 00` 一路漏过去，
    /// `video_seq` 永远是 None，切片出来的新文件就从裸关键帧开始，播放器建不起解码器。
    #[test]
    fn hevc_split_writes_sequence_header_into_new_segment() {
        let dir = std::env::temp_dir().join(format!("rsses_hevc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 真实的 HEVC hvcC：0x1C（关键帧 + CodecID 12）+ PacketType 0
        let hvcc: [u8; 6] = [0x1C, 0x00, 0x00, 0x00, 0x00, 0xAA];
        let key_a: [u8; 6] = [0x1C, 0x01, 0x00, 0x00, 0x85, 0x11];
        let key_b: [u8; 6] = [0x1C, 0x01, 0x00, 0x00, 0x85, 0x22];

        let mut src = Vec::new();
        src.extend_from_slice(b"FLV");
        src.push(1);
        src.push(0x05);
        src.extend_from_slice(&9u32.to_be_bytes());
        src.extend_from_slice(&0u32.to_be_bytes());
        write_tag(&mut src, TAG_VIDEO, &hvcc, 0).unwrap();
        write_tag(&mut src, TAG_VIDEO, &key_a, 40).unwrap();
        write_tag(&mut src, TAG_VIDEO, &key_b, 80).unwrap();

        let url = serve_flv(src);
        let mut idx = 0;
        let out = record_session(
            &reqwest::blocking::Client::new(),
            &url,
            // 字节阈值 30：hvcC 写完约 21 字节还不到，key_a 写完约 42 字节超阈值，
            // 于是 key_b 处切一刀，正好只切一段
            Limits {
                max_secs: None,
                max_bytes: Some(30),
            },
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            false,
            false,
            None,
            false,
            false,
            String::new,
            || {
                idx += 1;
                dir.join(format!("hevc-{idx}.flv"))
            },
            |_, _| {},
            |_| {},
        )
        .expect("录制应当成功");

        assert_eq!(out.segments.len(), 2, "字节到阈值应当切出一段");

        // 首段是顺序透传，hvcC 只在流里出现的那一次
        let first = std::fs::read(&out.segments[0].path).unwrap();
        assert_eq!(
            first.windows(6).filter(|w| *w == &hvcc[..]).count(),
            1,
            "首段不该重复写 hvcC"
        );

        // 新段：FLV 头(13) + tag 头(11) + body，第一个 tag 必须是 hvcC
        let second = std::fs::read(&out.segments[1].path).unwrap();
        assert!(second.len() > 13 + 11 + hvcc.len());
        assert_eq!(second[13], TAG_VIDEO, "新段第一个 tag 应当是视频");
        assert_eq!(
            &second[24..24 + hvcc.len()],
            &hvcc[..],
            "新段第一个 tag 的 body 必须是 hvcC，否则整段黑屏"
        );
        assert_eq!(
            second.windows(6).filter(|w| *w == &hvcc[..]).count(),
            1,
            "补发的序列头不该写两遍"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
