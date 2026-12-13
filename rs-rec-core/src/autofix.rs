//! 离线修复（AutoFix）。
//!
//! 只做「不改编码、只动容器层」的修复，对应官方 ToolBox 里 Fix 的部分：
//!
//! 1. **重复的序列头**：同一份 SPS/PPS（或 AAC config）被反复写进同一个文件。
//!    部分播放器中途重新初始化解码器，表现就是花屏一下。这里只保留第一次出现的。
//! 2. **完全重复的包**：网络重传会让同一个 tag 连写两遍，muxer 会报时间戳冲突。
//!    判定标准与 C# `RemoveDuplicatedChunkRule` 一致——类型、时间戳、内容全等才算。
//! 3. **时间戳跳变 / 回退**：复用 `TsFixer`，与录制侧同一套逻辑。
//! 4. **重算 `onMetaData`**：时长、码率按修复后的时间轴重算，`keyframes` / `filesize` 删掉。
//!    旧的时间轴已经不对，留着 `keyframes` 只会让播放器 seek 到错误位置。
//! 5. **序列头变化就切文件**：直播中途换分辨率/编码参数时，旧文件里混写新旧 header
//!    必然花屏。这里按 header 变化把输出切成 `_p001`、`_p002`…，每段自带 FLV 头、
//!    自带一份按本段重算的元数据，时间戳各自从 0 起。
//! 6. **损坏 tag 的重同步**：tag 长度读到离谱值、或中间夹了垃圾字节时，不再直接报错，
//!    而是向后找第一个「长度自洽 + PreviousTagSize 对得上 + 下一个头也像样」的位置继续。
//!    跳过的字节数会如实报出来。
//!
//! 还没做的：把切出来的多段自动合并成可播放的单个文件（那是 Remux 的活）。

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::amf::{self, Value};
use crate::flv::{
    is_aac_sequence_header, is_video_sequence_header, write_tag, TagHeader, TsFixer, TAG_AUDIO,
    TAG_SCRIPT, TAG_VIDEO,
};

/// 单个 tag 的 body 上限。超过它基本可以确定是文件损坏（data_size 读花了），
/// 继续按它分配内存会把进程撑爆。
const MAX_TAG_BODY: u32 = 16 * 1024 * 1024;

const TAG_HEADER_LEN: u64 = 11;
const FLV_HEADER_LEN: u64 = 13;
const PREV_TAG_SIZE_LEN: u64 = 4;

/// 元数据的处理结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaOutcome {
    Rewritten,
    Kept,
    Created,
}

/// 单个输出段的报告
#[derive(Debug, Clone)]
pub struct SegmentReport {
    pub file: String,
    pub tags_in: u64,
    pub tags_out: u64,
    pub duplicate_chunks: u64,
    pub duplicate_headers: u64,
    pub scripts_dropped: u64,
    pub timestamp_jumps: u32,
    pub duration_ms: u32,
    pub bytes_out: u64,
    pub metadata: MetaOutcome,
    /// 这一段里因为损坏被跳过的字节
    pub skipped_bytes: u64,
}

/// 整体报告：聚合数字 + 每段明细
#[derive(Debug, Clone)]
pub struct FixReport {
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub tags_in: u64,
    pub tags_out: u64,
    pub duplicate_chunks: u64,
    pub duplicate_headers: u64,
    pub timestamp_jumps: u32,
    /// 所有段的时长之和（毫秒）
    pub duration_ms: u32,
    /// 因为损坏跳过的总字节数
    pub skipped_bytes: u64,
    /// 触发重同步的次数
    pub resyncs: u32,
    pub segments: Vec<SegmentReport>,
}

// ---------------------------------------------------------------------------
// 过滤
// ---------------------------------------------------------------------------

enum Feed {
    Keep(u32),
    DupHeader,
    DupChunk,
}

/// FNV-1a 64。只用来快速排除「不可能相同」的包，
/// 命中后再比长度和内容，不依赖哈希的碰撞概率。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

struct Filter {
    prev: Option<(u8, u32, usize, u64)>,
    last_video_header: Option<Vec<u8>>,
    last_audio_header: Option<Vec<u8>>,
    fixer: TsFixer,
}

impl Filter {
    fn new() -> Self {
        Self {
            prev: None,
            last_video_header: None,
            last_audio_header: None,
            fixer: TsFixer::new(),
        }
    }

    fn feed(&mut self, tag_type: u8, ts: u32, body: &[u8]) -> Feed {
        if tag_type == TAG_VIDEO && is_video_sequence_header(body) {
            if self
                .last_video_header
                .as_ref()
                .is_some_and(|b| b.as_slice() == body)
            {
                return Feed::DupHeader;
            }
            self.last_video_header = Some(body.to_vec());
        } else if tag_type == TAG_AUDIO && is_aac_sequence_header(body) {
            if self
                .last_audio_header
                .as_ref()
                .is_some_and(|b| b.as_slice() == body)
            {
                return Feed::DupHeader;
            }
            self.last_audio_header = Some(body.to_vec());
        }

        let hash = fnv1a(body);
        if let Some((ptype, pts, plen, phash)) = self.prev {
            if ptype == tag_type && pts == ts && plen == body.len() && phash == hash {
                return Feed::DupChunk;
            }
        }
        self.prev = Some((tag_type, ts, body.len(), hash));
        Feed::Keep(self.fixer.fix(tag_type, ts))
    }
}

// ---------------------------------------------------------------------------
// 按字节区间读 tag，带损坏重同步
// ---------------------------------------------------------------------------

struct RawTag {
    /// tag header 在文件里的起始偏移，用来切段
    start: u64,
    header: TagHeader,
    body: Vec<u8>,
}

struct TagScanner {
    f: File,
    pos: u64,
    end: u64,
    buf: Vec<u8>,
    skipped: u64,
    resyncs: u32,
}

impl TagScanner {
    fn new(path: &Path, start: u64, end: u64) -> Result<Self, String> {
        let f = File::open(path).map_err(|e| format!("打开输入失败: {e}"))?;
        Ok(Self {
            f,
            pos: start,
            end,
            buf: vec![0u8; 1 << 16],
            skipped: 0,
            resyncs: 0,
        })
    }

    /// 从 off 读满 out。越界或读不满返回 false（不算错误，交给调用方判断）。
    fn read_at(&mut self, off: u64, out: &mut [u8]) -> bool {
        if off.saturating_add(out.len() as u64) > self.end {
            return false;
        }
        if self.f.seek(SeekFrom::Start(off)).is_err() {
            return false;
        }
        self.f.read_exact(out).is_ok()
    }

    fn read_u32(&mut self, off: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        if self.read_at(off, &mut b) {
            Some(u32::from_be_bytes(b))
        } else {
            None
        }
    }

    fn header_at(&mut self, off: u64) -> Option<TagHeader> {
        if off + TAG_HEADER_LEN > self.end {
            return None;
        }
        let mut hb = [0u8; 11];
        if !self.read_at(off, &mut hb) {
            return None;
        }
        Some(TagHeader::parse(&hb))
    }

    /// 一个位置能不能当 tag 起点：类型合法、长度合理、PreviousTagSize 对得上、
    /// 而且下一个位置的头也像 tag（最后一个 tag 没有下一个，允许缺省）。
    fn is_boundary(&mut self, off: u64) -> bool {
        let Some(h) = self.header_at(off) else {
            return false;
        };
        if !matches!(h.tag_type, TAG_AUDIO | TAG_VIDEO | TAG_SCRIPT) {
            return false;
        }
        if h.data_size == 0 || h.data_size > MAX_TAG_BODY {
            return false;
        }
        let body_end = off + TAG_HEADER_LEN + h.data_size as u64;
        if body_end + PREV_TAG_SIZE_LEN > self.end {
            return false;
        }
        match self.read_u32(body_end) {
            Some(v) if v == h.data_size + TAG_HEADER_LEN as u32 => {}
            _ => return false,
        }
        let next = body_end + PREV_TAG_SIZE_LEN;
        if next >= self.end {
            return true;
        }
        match self.header_at(next) {
            Some(nh) => {
                matches!(nh.tag_type, TAG_AUDIO | TAG_VIDEO | TAG_SCRIPT)
                    && nh.data_size > 0
                    && nh.data_size <= MAX_TAG_BODY
            }
            None => false,
        }
    }

    /// 从 from 向后找第一个合法的 tag 边界，找不到返回 None（文件尾部全是垃圾）
    fn find_boundary(&mut self, from: u64) -> Option<u64> {
        let mut p = from;
        while p + TAG_HEADER_LEN <= self.end {
            let want = ((self.end - p).min(self.buf.len() as u64)) as usize;
            if want < TAG_HEADER_LEN as usize {
                return None;
            }
            let mut chunk = std::mem::take(&mut self.buf);
            let ok = self.read_at(p, &mut chunk[..want]);
            if !ok {
                self.buf = chunk;
                return None;
            }
            // 只对「类型字节像 tag」的位置做完整校验，避免逐字节都去 seek
            for i in 0..want.saturating_sub(TAG_HEADER_LEN as usize) {
                let t = chunk[i] & 0x1F;
                if t != TAG_AUDIO && t != TAG_VIDEO && t != TAG_SCRIPT {
                    continue;
                }
                let cand = p + i as u64;
                if self.is_boundary(cand) {
                    return Some(cand);
                }
            }
            self.buf = chunk;
            p += want.saturating_sub(TAG_HEADER_LEN as usize) as u64;
        }
        None
    }

    /// 读下一个 tag；遇到损坏就跳过并继续。返回 None 表示到文件/区间末尾。
    fn next(&mut self) -> Result<Option<RawTag>, String> {
        loop {
            if self.pos + TAG_HEADER_LEN > self.end {
                return Ok(None);
            }
            let start = self.pos;
            let Some(h) = self.header_at(start) else {
                return Ok(None);
            };
            let type_ok = matches!(h.tag_type, TAG_AUDIO | TAG_VIDEO | TAG_SCRIPT);
            let size_ok = h.data_size > 0 && h.data_size <= MAX_TAG_BODY;
            let body_end = start + TAG_HEADER_LEN + h.data_size as u64;

            if type_ok && size_ok {
                if body_end + PREV_TAG_SIZE_LEN > self.end {
                    // 头是好的但 body 不够，基本是录制中断留下的尾巴，正常结束
                    return Ok(None);
                }
                let mut body = vec![0u8; h.data_size as usize];
                if self.read_at(start + TAG_HEADER_LEN, &mut body) {
                    let prev_ok = self
                        .read_u32(body_end)
                        .is_some_and(|v| v == h.data_size + TAG_HEADER_LEN as u32);
                    if prev_ok {
                        self.pos = body_end + PREV_TAG_SIZE_LEN;
                        return Ok(Some(RawTag {
                            start,
                            header: h,
                            body,
                        }));
                    }
                }
            }

            // 到这里说明这一处不是合法 tag：向后找下一个能对上的位置
            match self.find_boundary(start + 1) {
                Some(next) => {
                    self.skipped += next - start;
                    self.resyncs += 1;
                    self.pos = next;
                }
                None => return Ok(None),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 分段扫描
// ---------------------------------------------------------------------------

struct SegScan {
    start: u64,
    end: u64,
    tags_in: u64,
    duplicate_chunks: u64,
    duplicate_headers: u64,
    scripts: u64,
    script_body: Option<Vec<u8>>,
    has_video: bool,
    has_audio: bool,
    video_bytes: u64,
    audio_bytes: u64,
    last_ts: u32,
}

impl SegScan {
    fn new(start: u64) -> Self {
        Self {
            start,
            end: start,
            tags_in: 0,
            duplicate_chunks: 0,
            duplicate_headers: 0,
            scripts: 0,
            script_body: None,
            has_video: false,
            has_audio: false,
            video_bytes: 0,
            audio_bytes: 0,
            last_ts: 0,
        }
    }

    fn has_content(&self) -> bool {
        self.has_video || self.has_audio
    }
}

struct ScanResult {
    segments: Vec<SegScan>,
    flv_header: Vec<u8>,
    /// 全文件第一份元数据，作为每段元数据的模板
    template_script: Option<Vec<u8>>,
    resyncs: u32,
}

/// 扫一遍：切出段边界，同时把每段的统计（时长、码率、跳变次数）算完。
/// 这样写出阶段只需要再读一遍对应区间。
fn scan(input: &Path) -> Result<ScanResult, String> {
    let len = std::fs::metadata(input)
        .map_err(|e| format!("读不到输入文件: {e}"))?
        .len();
    if len < FLV_HEADER_LEN {
        return Err("文件太短，连 FLV 头都没有".to_string());
    }
    let mut f = File::open(input).map_err(|e| format!("打开输入失败: {e}"))?;
    let mut flv_header = vec![0u8; FLV_HEADER_LEN as usize];
    f.read_exact(&mut flv_header)
        .map_err(|e| format!("读 FLV 头失败: {e}"))?;
    if &flv_header[0..3] != b"FLV" {
        return Err(format!("不是 FLV 文件，开头是 {:02X?}", &flv_header[0..3]));
    }

    let mut scanner = TagScanner::new(input, FLV_HEADER_LEN, len)?;
    let mut segments: Vec<SegScan> = Vec::new();
    let mut cur = SegScan::new(FLV_HEADER_LEN);
    let mut filter = Filter::new();
    // 跨段比较用的「当前 header」，段内是否重复由 filter 管
    let mut last_video: Option<Vec<u8>> = None;
    let mut last_audio: Option<Vec<u8>> = None;
    let mut template_script: Option<Vec<u8>> = None;

    while let Some(tag) = scanner.next()? {
        let h = tag.header;

        if h.tag_type == TAG_SCRIPT {
            cur.tags_in += 1;
            cur.scripts += 1;
            if template_script.is_none() {
                template_script = Some(tag.body.clone());
            }
            if cur.script_body.is_none() {
                cur.script_body = Some(tag.body);
            }
            continue;
        }

        let mut changed = false;
        if h.tag_type == TAG_VIDEO && is_video_sequence_header(&tag.body) {
            if last_video
                .as_ref()
                .is_some_and(|b| b.as_slice() != tag.body.as_slice())
            {
                changed = true;
            }
            last_video = Some(tag.body.clone());
        } else if h.tag_type == TAG_AUDIO && is_aac_sequence_header(&tag.body) {
            if last_audio
                .as_ref()
                .is_some_and(|b| b.as_slice() != tag.body.as_slice())
            {
                changed = true;
            }
            last_audio = Some(tag.body.clone());
        }

        if changed && cur.has_content() {
            cur.end = tag.start;
            segments.push(cur);
            cur = SegScan::new(tag.start);
            filter = Filter::new();
        }

        cur.tags_in += 1;
        match h.tag_type {
            TAG_VIDEO => {
                cur.has_video = true;
                cur.video_bytes += tag.body.len() as u64;
            }
            TAG_AUDIO => {
                cur.has_audio = true;
                cur.audio_bytes += tag.body.len() as u64;
            }
            _ => {}
        }

        match filter.feed(h.tag_type, h.timestamp, &tag.body) {
            Feed::Keep(ts) => cur.last_ts = ts,
            Feed::DupHeader => cur.duplicate_headers += 1,
            Feed::DupChunk => cur.duplicate_chunks += 1,
        }
    }
    cur.end = len;
    if cur.has_content() {
        segments.push(cur);
    } else if let Some(last) = segments.last_mut() {
        // 尾部只有 script tag 之类，算进上一段
        last.end = len;
    }

    Ok(ScanResult {
        segments,
        flv_header,
        template_script,
        resyncs: scanner.resyncs,
    })
}

// ---------------------------------------------------------------------------
// 元数据
// ---------------------------------------------------------------------------

fn set_field(fields: &mut Vec<(String, Value)>, key: &str, v: Value) {
    if let Some(slot) = fields.iter_mut().find(|(k, _)| k == key) {
        slot.1 = v;
    } else {
        fields.push((key.to_string(), v));
    }
}

fn updated_metadata(
    mut fields: Vec<(String, Value)>,
    has_video: bool,
    has_audio: bool,
    video_bytes: u64,
    audio_bytes: u64,
    duration_ms: u32,
    ecma: bool,
) -> Value {
    let duration = duration_ms as f64 / 1000.0;
    fields.retain(|(k, _)| k != "keyframes" && k != "filesize");
    set_field(&mut fields, "duration", Value::Number(duration));
    set_field(&mut fields, "hasVideo", Value::Bool(has_video));
    set_field(&mut fields, "hasAudio", Value::Bool(has_audio));
    if duration > 0.0 {
        set_field(
            &mut fields,
            "videodatarate",
            Value::Number(video_bytes as f64 * 8.0 / duration / 1000.0),
        );
        set_field(
            &mut fields,
            "audiodatarate",
            Value::Number(audio_bytes as f64 * 8.0 / duration / 1000.0),
        );
    }
    if ecma {
        Value::EcmaArray(fields)
    } else {
        Value::Object(fields)
    }
}

enum MetaPlan {
    Write(Vec<u8>),
    KeepOriginal(Vec<u8>),
}

fn plan_metadata(script: Option<&[u8]>, seg: &SegScan) -> (MetaPlan, MetaOutcome) {
    let build = |fields: Vec<(String, Value)>, ecma: bool| -> MetaPlan {
        let meta = updated_metadata(
            fields,
            seg.has_video,
            seg.has_audio,
            seg.video_bytes,
            seg.audio_bytes,
            seg.last_ts,
            ecma,
        );
        let mut buf = Vec::new();
        let _ = amf::encode_metadata(&mut buf, &meta);
        MetaPlan::Write(buf)
    };

    match script {
        None => (build(Vec::new(), true), MetaOutcome::Created),
        Some(raw) => match amf::parse_metadata(raw) {
            Some(Value::Object(fields)) => (build(fields, false), MetaOutcome::Rewritten),
            Some(Value::EcmaArray(fields)) => (build(fields, true), MetaOutcome::Rewritten),
            _ => (MetaPlan::KeepOriginal(raw.to_vec()), MetaOutcome::Kept),
        },
    }
}

// ---------------------------------------------------------------------------
// 写出
// ---------------------------------------------------------------------------

fn write_one_segment(
    input: &Path,
    seg: &SegScan,
    out_path: &Path,
    flv_header: &[u8],
    script: Option<&[u8]>,
) -> Result<SegmentReport, String> {
    let (plan, outcome) = plan_metadata(script, seg);

    let fout =
        File::create(out_path).map_err(|e| format!("创建 {} 失败: {e}", out_path.display()))?;
    let mut out = BufWriter::with_capacity(1 << 20, fout);
    out.write_all(flv_header)
        .map_err(|e| format!("写 FLV 头失败: {e}"))?;

    match &plan {
        MetaPlan::Write(body) | MetaPlan::KeepOriginal(body) => {
            write_tag(&mut out, TAG_SCRIPT, body, 0).map_err(|e| format!("写元数据失败: {e}"))?;
        }
    }

    let mut scanner = TagScanner::new(input, seg.start, seg.end)?;
    let mut filter = Filter::new();
    let mut tags_out: u64 = 1; // 上面的 script tag
    let mut dup_chunks = 0u64;
    let mut dup_headers = 0u64;
    let mut writes_since_flush = 0u32;

    while let Some(tag) = scanner.next()? {
        let h = tag.header;
        if h.tag_type == TAG_SCRIPT {
            continue; // 元数据统一重写成开头那一个
        }
        match filter.feed(h.tag_type, h.timestamp, &tag.body) {
            Feed::Keep(ts) => {
                write_tag(&mut out, h.tag_type, &tag.body, ts)
                    .map_err(|e| format!("写 tag 失败: {e}"))?;
                tags_out += 1;
                writes_since_flush += 1;
                if writes_since_flush >= 4096 {
                    out.flush().map_err(|e| format!("落盘失败: {e}"))?;
                    writes_since_flush = 0;
                }
            }
            Feed::DupHeader => dup_headers += 1,
            Feed::DupChunk => dup_chunks += 1,
        }
    }

    out.flush().map_err(|e| format!("落盘失败: {e}"))?;
    let bytes_out = std::fs::metadata(out_path)
        .map_err(|e| format!("统计输出失败: {e}"))?
        .len();

    Ok(SegmentReport {
        file: out_path.display().to_string(),
        tags_in: seg.tags_in,
        tags_out,
        duplicate_chunks: dup_chunks,
        duplicate_headers: dup_headers,
        scripts_dropped: seg.scripts,
        timestamp_jumps: filter.fixer.jumps(),
        duration_ms: seg.last_ts,
        bytes_out,
        metadata: outcome,
        skipped_bytes: scanner.skipped,
    })
}

// ---------------------------------------------------------------------------
// 分析（`analyze` 子命令）：只读一遍，一个字节都不写
// ---------------------------------------------------------------------------

/// 单个流的帧统计，对应 C# 的 `FlvStats`
#[derive(Debug, Clone, Default)]
pub struct FrameStats {
    pub frame_count: u32,
    pub frames_per_second: f64,
    /// 帧时长（毫秒）→ 出现次数
    pub frame_durations: std::collections::BTreeMap<u32, u32>,
}

impl FrameStats {
    fn add_gap(&mut self, gap_ms: u32) {
        *self.frame_durations.entry(gap_ms).or_insert(0) += 1;
    }

    /// 取出现最多的帧间隔，用来推「这一路大概多少帧」
    fn dominant_gap(&self) -> Option<u32> {
        self.frame_durations
            .iter()
            .max_by_key(|(_, n)| *n)
            .map(|(gap, _)| *gap)
    }
}

/// `analyze` 的结果，字段对齐 C# 的 `AnalyzeResponse`（JSON 也按 PascalCase 输出）
#[derive(Debug, Clone, Default)]
pub struct AnalyzeReport {
    pub input_path: String,
    pub need_fix: bool,
    pub unrepairable: bool,
    pub ffmpeg_detected: bool,
    pub output_file_count: u32,
    pub video: FrameStats,
    pub audio: FrameStats,
    pub issue_other: u32,
    pub issue_unrepairable: u32,
    pub issue_timestamp_jump: u32,
    pub issue_timestamp_offset: u32,
    pub issue_decoding_header: u32,
    pub issue_repeating_data: u32,
}

impl AnalyzeReport {
    /// 转成与 C# `analyze --json` 同形的 JSON（PascalCase，Newtonsoft 默认风格）
    pub fn to_json(&self) -> serde_json::Value {
        let stats = |s: &FrameStats| {
            let mut map = serde_json::Map::new();
            for (gap, n) in &s.frame_durations {
                map.insert(gap.to_string(), serde_json::json!(n));
            }
            serde_json::json!({
                "FrameCount": s.frame_count,
                "FramePerSecond": s.frames_per_second,
                "FrameDurations": serde_json::Value::Object(map),
            })
        };
        serde_json::json!({
            "InputPath": self.input_path,
            "NeedFix": self.need_fix,
            "Unrepairable": self.unrepairable,
            "FfmpegDetected": self.ffmpeg_detected,
            "OutputFileCount": self.output_file_count,
            "VideoStats": stats(&self.video),
            "AudioStats": stats(&self.audio),
            "IssueTypeOther": self.issue_other,
            "IssueTypeUnrepairable": self.issue_unrepairable,
            "IssueTypeTimestampJump": self.issue_timestamp_jump,
            "IssueTypeTimestampOffset": self.issue_timestamp_offset,
            "IssueTypeDecodingHeader": self.issue_decoding_header,
            "IssueTypeRepeatingData": self.issue_repeating_data,
        })
    }

    /// 终端里给人看的摘要（不追求 C# 的 Figlet 大字，能读就行）
    pub fn summary(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!("输入      {}\n", self.input_path));
        s.push_str(&format!(
            "结论      {}\n",
            if self.need_fix {
                "需要修复"
            } else {
                "没有发现问题"
            }
        ));
        s.push_str(&format!("修复后输出 {} 个文件\n", self.output_file_count));
        s.push_str(&format!(
            "视频      {} 帧  {:.2} fps\n",
            self.video.frame_count, self.video.frames_per_second
        ));
        s.push_str(&format!(
            "音频      {} 帧  {:.2} fps\n",
            self.audio.frame_count, self.audio.frames_per_second
        ));
        if self.ffmpeg_detected {
            s.push_str("注意      像是 FFmpeg 写出来的，原始流之外的文件可能修不了\n");
        }
        s.push_str(&format!(
            "问题      重复数据 {} / 解码头 {} / 时间戳跳变 {} / 偏移 {} / 其他 {} / 不可修 {}\n",
            self.issue_repeating_data,
            self.issue_decoding_header,
            self.issue_timestamp_jump,
            self.issue_timestamp_offset,
            self.issue_other,
            self.issue_unrepairable
        ));
        s
    }
}

/// 从元数据里取 `encoder`（C# 用 `FfmpegDetectionRule` 判这文件是不是 FFmpeg 写的）
fn script_encoder(body: &[u8]) -> Option<String> {
    let v = amf::parse_metadata(body)?;
    let fields = match v {
        amf::Value::EcmaArray(f) | amf::Value::Object(f) => f,
        _ => return None,
    };
    fields.into_iter().find_map(|(k, val)| {
        if k.eq_ignore_ascii_case("encoder") {
            if let amf::Value::String(s) = val {
                return Some(s);
            }
        }
        None
    })
}

/// 只读分析：跑一遍修复时用的同一套过滤/跳变判定，但不落盘。
///
/// 走 Filter 而不是另写一套判重，是为了让「analyze 说没问题」和「fix 不改东西」
/// 永远是同一个结论——两套逻辑迟早会漂。
pub fn analyze_file(input: &Path) -> Result<AnalyzeReport, String> {
    let scan = scan(input)?;
    if scan.segments.is_empty() {
        return Err("没找到任何音视频 tag".to_string());
    }

    let mut dup_chunks = 0u64;
    let mut dup_headers = 0u64;
    let mut jumps = 0u32;
    let mut video = FrameStats::default();
    let mut audio = FrameStats::default();
    let mut ffmpeg_detected = false;

    for seg in &scan.segments {
        let mut scanner = TagScanner::new(input, seg.start, seg.end)?;
        let mut filter = Filter::new();
        let mut last_v: Option<u32> = None;
        let mut last_a: Option<u32> = None;

        while let Some(tag) = scanner.next()? {
            let h = tag.header;
            if h.tag_type == TAG_SCRIPT {
                if let Some(enc) = script_encoder(&tag.body) {
                    if enc.to_ascii_lowercase().contains("lavf") {
                        ffmpeg_detected = true;
                    }
                }
                continue;
            }
            match filter.feed(h.tag_type, h.timestamp, &tag.body) {
                Feed::Keep(ts) => {
                    if h.tag_type == TAG_VIDEO {
                        video.frame_count += 1;
                        if let Some(p) = last_v {
                            video.add_gap(ts.saturating_sub(p));
                        }
                        last_v = Some(ts);
                    } else if h.tag_type == TAG_AUDIO {
                        audio.frame_count += 1;
                        if let Some(p) = last_a {
                            audio.add_gap(ts.saturating_sub(p));
                        }
                        last_a = Some(ts);
                    }
                }
                Feed::DupHeader => dup_headers += 1,
                Feed::DupChunk => dup_chunks += 1,
            }
        }
        jumps += filter.fixer.jumps();
    }

    // 帧率按「出现最多的帧间隔」算，比直接除以总时长稳：
    // 录播两头常有一段空白，除下来会把帧率拉低。
    let fps = |s: &FrameStats| -> f64 {
        match s.dominant_gap() {
            Some(g) if g > 0 => 1000.0 / g as f64,
            _ => 0.0,
        }
    };
    video.frames_per_second = fps(&video);
    audio.frames_per_second = fps(&audio);

    let need_fix = scan.segments.len() != 1
        || dup_chunks > 0
        || dup_headers > 0
        || jumps > 0
        || scan.resyncs > 0;

    Ok(AnalyzeReport {
        input_path: input.display().to_string(),
        need_fix,
        // Rust 侧目前不区分「不可修复」，一律报 0；C# 那套分类依赖它的规则集
        unrepairable: false,
        ffmpeg_detected,
        output_file_count: scan.segments.len() as u32,
        video,
        audio,
        issue_other: scan.resyncs,
        issue_unrepairable: 0,
        issue_timestamp_jump: jumps,
        issue_timestamp_offset: 0,
        issue_decoding_header: dup_headers as u32,
        issue_repeating_data: dup_chunks as u32,
    })
}

fn segment_paths(output: &Path, n: usize) -> Vec<PathBuf> {
    if n <= 1 {
        return vec![output.to_path_buf()];
    }
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());
    let dir = output.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    (1..=n)
        .map(|i| dir.join(format!("{stem}_p{i:03}.flv")))
        .collect()
}

/// 把 `input` 修到 `output`。序列头变化时会输出多个文件：`<stem>_p001.flv` …
pub fn fix_file(input: &Path, output: &Path) -> Result<FixReport, String> {
    let same = match (input.canonicalize(), output.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same {
        return Err("输入和输出是同一个文件，请换一个输出路径".to_string());
    }
    let bytes_in = std::fs::metadata(input)
        .map_err(|e| format!("读不到输入文件: {e}"))?
        .len();

    let scan = scan(input)?;
    if scan.segments.is_empty() {
        return Err("没找到任何音视频 tag".to_string());
    }

    let paths = segment_paths(output, scan.segments.len());
    let mut reports = Vec::with_capacity(scan.segments.len());
    for (seg, path) in scan.segments.iter().zip(paths.iter()) {
        // 段内没有 script 就用全文件第一份当模板，保证各段字段一致
        let script = seg
            .script_body
            .as_deref()
            .or(scan.template_script.as_deref());
        reports.push(write_one_segment(
            input,
            seg,
            path,
            &scan.flv_header,
            script,
        )?);
    }

    Ok(FixReport {
        bytes_in,
        bytes_out: reports.iter().map(|r| r.bytes_out).sum(),
        tags_in: reports.iter().map(|r| r.tags_in).sum(),
        tags_out: reports.iter().map(|r| r.tags_out).sum(),
        duplicate_chunks: reports.iter().map(|r| r.duplicate_chunks).sum(),
        duplicate_headers: reports.iter().map(|r| r.duplicate_headers).sum(),
        timestamp_jumps: reports.iter().map(|r| r.timestamp_jumps).sum(),
        duration_ms: reports.iter().map(|r| r.duration_ms).sum(),
        skipped_bytes: reports.iter().map(|r| r.skipped_bytes).sum(),
        resyncs: scan.resyncs,
        segments: reports,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flv::FlvReader;
    use std::io::BufReader;

    fn build(tags: &[(u8, &[u8], u32)]) -> Vec<u8> {
        let mut src = Vec::new();
        src.extend_from_slice(b"FLV");
        src.push(1);
        src.push(0x05);
        src.extend_from_slice(&9u32.to_be_bytes());
        src.extend_from_slice(&0u32.to_be_bytes());
        for (ty, body, ts) in tags {
            write_tag(&mut src, *ty, body, *ts).unwrap();
        }
        src
    }

    fn metadata_body(fields: Vec<(String, Value)>) -> Vec<u8> {
        let mut buf = Vec::new();
        amf::encode_metadata(&mut buf, &Value::EcmaArray(fields)).unwrap();
        buf
    }

    fn read_back(path: &Path) -> (Vec<u8>, Vec<u64>, Option<Vec<u8>>, Vec<Vec<u8>>) {
        let f = File::open(path).unwrap();
        let mut r = FlvReader::new(BufReader::new(f)).unwrap();
        let mut types = Vec::new();
        let mut ts = Vec::new();
        let mut script = None;
        let mut bodies = Vec::new();
        loop {
            match r.read_tag() {
                Ok((h, body)) => {
                    if h.tag_type == TAG_SCRIPT && script.is_none() {
                        script = Some(body.clone());
                    }
                    types.push(h.tag_type);
                    ts.push(h.timestamp as u64);
                    bodies.push(body);
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("{e}"),
            }
        }
        (types, ts, script, bodies)
    }

    /// 每个测试独占一个目录，且**每次进来先清空**。
    /// 断言失败会让末尾的清理被跳过，固定路径会因此把上一次的产物留给下一次，
    /// 造成「一次失败之后永远失败」的假象（曾经把 `out.flv` 残留成孤儿）。
    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 重复头 + 重复包 + 跳变，三件事一次修复里全部生效
    #[test]
    fn fixes_duplicates_and_jumps() {
        let hdr_a: &[u8] = &[0x17, 0x00, 0x00, 0x00, 0x00, 0xAA];
        let hdr_audio: &[u8] = &[0xAF, 0x00, 0x12, 0x10];
        let key: &[u8] = &[0x17, 0x01, 0x00, 0x11, 0x22];
        let key2: &[u8] = &[0x17, 0x01, 0x00, 0x33, 0x44];
        let meta = metadata_body(vec![("duration".to_string(), Value::Number(999.0))]);

        let src = build(&[
            (TAG_SCRIPT, &meta, 0),
            (TAG_VIDEO, hdr_a, 500_000),
            (TAG_VIDEO, key, 500_000),
            (TAG_VIDEO, hdr_a, 500_000),
            (TAG_VIDEO, key, 500_000),
            (TAG_VIDEO, key2, 500_600),
            (TAG_AUDIO, hdr_audio, 500_600),
            (TAG_AUDIO, &[0xAF, 0x01, 0x01], 500_620),
        ]);

        let dir = tmpdir("rs_autofix_test");
        let inp = dir.join("in.flv");
        let outp = dir.join("out.flv");
        std::fs::write(&inp, &src).unwrap();

        let report = fix_file(&inp, &outp).unwrap();
        assert_eq!(report.segments.len(), 1, "只换重复头不该切段");
        assert_eq!(report.tags_in, 8);
        assert_eq!(report.duplicate_headers, 1);
        assert_eq!(report.duplicate_chunks, 1);
        assert_eq!(report.tags_out, 6);
        assert_eq!(report.segments[0].metadata, MetaOutcome::Rewritten);
        assert_eq!(report.bytes_in, src.len() as u64);

        let (types, ts, script, _) = read_back(&outp);
        assert_eq!(types.len(), 6);
        assert_eq!(types[0], TAG_SCRIPT);
        assert_eq!(ts[1], 0);
        assert!(
            ts[1..].windows(2).all(|w| w[0] < w[1]),
            "时间戳必须严格递增: {ts:?}"
        );
        assert!(report.duration_ms < 100);

        let meta = amf::parse_metadata_exact(&script.unwrap()).expect("输出元数据必须自洽");
        let Value::EcmaArray(fields) = meta else {
            panic!("不是 ECMA 数组")
        };
        assert_eq!(
            fields
                .iter()
                .find(|(k, _)| k == "duration")
                .map(|(_, v)| v.clone()),
            Some(Value::Number(report.duration_ms as f64 / 1000.0))
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// analyze 只读一遍，不产出文件；重复包/重复头/切段都要如实报出来
    #[test]
    fn analyze_reports_issues_without_writing() {
        let hdr_a: &[u8] = &[0x17, 0x00, 0x00, 0x00, 0x00, 0xAA];
        let hdr_audio: &[u8] = &[0xAF, 0x00, 0x12, 0x10];
        let key: &[u8] = &[0x17, 0x01, 0x00, 0x11, 0x22];
        let key2: &[u8] = &[0x17, 0x01, 0x00, 0x33, 0x44];
        let meta = metadata_body(vec![("duration".to_string(), Value::Number(999.0))]);

        let src = build(&[
            (TAG_SCRIPT, &meta, 0),
            (TAG_VIDEO, hdr_a, 500_000),
            (TAG_VIDEO, key, 500_000),
            (TAG_VIDEO, hdr_a, 500_000),
            (TAG_VIDEO, key, 500_000),
            (TAG_VIDEO, key2, 500_033),
            (TAG_AUDIO, hdr_audio, 500_033),
            (TAG_AUDIO, &[0xAF, 0x01, 0x01], 500_054),
        ]);

        let dir = tmpdir("rs_analyze_test");
        let inp = dir.join("in.flv");
        std::fs::write(&inp, &src).unwrap();

        let r = analyze_file(&inp).unwrap();
        assert!(r.need_fix, "有重复数据就必须判需要修复");
        assert_eq!(r.output_file_count, 1);
        assert_eq!(r.issue_repeating_data, 1);
        assert_eq!(r.issue_decoding_header, 1);
        assert_eq!(r.issue_timestamp_jump, 0);
        assert_eq!(r.video.frame_count, 3, "重复头与重复包都不计入帧数");
        assert_eq!(r.audio.frame_count, 2);
        assert!(!r.ffmpeg_detected);

        // 只分析，目录里除了输入不该多出任何文件
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names,
            vec!["in.flv".to_string()],
            "analyze 不许写盘: {names:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 干净的流不该被误报
    #[test]
    fn analyze_clean_stream_needs_no_fix() {
        let hdr_a: &[u8] = &[0x17, 0x00, 0x00, 0x00, 0x00, 0xAA];
        let key: &[u8] = &[0x17, 0x01, 0x00, 0x11, 0x22];
        let meta = metadata_body(vec![(
            "encoder".to_string(),
            Value::String("Lavf60.16.100".into()),
        )]);

        let src = build(&[
            (TAG_SCRIPT, &meta, 0),
            (TAG_VIDEO, hdr_a, 0),
            (TAG_VIDEO, key, 33),
            (TAG_VIDEO, key, 66),
            (TAG_AUDIO, &[0xAF, 0x01, 0x01], 0),
            (TAG_AUDIO, &[0xAF, 0x01, 0x02], 21),
            (TAG_AUDIO, &[0xAF, 0x01, 0x03], 42),
        ]);

        let dir = tmpdir("rs_analyze_clean");
        let inp = dir.join("in.flv");
        std::fs::write(&inp, &src).unwrap();

        let r = analyze_file(&inp).unwrap();
        assert!(!r.need_fix, "干净流不该报需要修复");
        assert_eq!(r.output_file_count, 1);
        assert_eq!(r.video.frame_count, 3);
        assert_eq!(r.audio.frame_count, 3);
        assert!(r.ffmpeg_detected, "encoder 带 Lavf 就该认出来");
        assert!((r.video.frames_per_second - 1000.0 / 33.0).abs() < 0.01);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 序列头变化必须切成两个文件，各自从 0 开始、各自带新元数据
    #[test]
    fn header_change_splits_into_files() {
        let hdr_a: &[u8] = &[0x17, 0x00, 0x00, 0x00, 0x00, 0xA1];
        let hdr_b: &[u8] = &[0x17, 0x00, 0x00, 0x00, 0x00, 0xB2];
        let key = [0x17u8, 0x01, 0x00, 0x11];
        let meta = metadata_body(vec![("duration".to_string(), Value::Number(1.0))]);

        let src = build(&[
            (TAG_SCRIPT, &meta, 0),
            (TAG_VIDEO, hdr_a, 0),
            (TAG_VIDEO, &key, 0),
            (TAG_VIDEO, &[0x17, 0x01, 0x00, 0x12], 40),
            // 分辨率变了：新 SPS/PPS
            (TAG_VIDEO, hdr_b, 80),
            (TAG_VIDEO, &key, 80),
            (TAG_VIDEO, &[0x17, 0x01, 0x00, 0x13], 120),
        ]);

        let dir = tmpdir("rs_autofix_split");
        let inp = dir.join("in.flv");
        std::fs::write(&inp, &src).unwrap();
        let outp = dir.join("out.flv");

        let report = fix_file(&inp, &outp).unwrap();
        assert_eq!(report.segments.len(), 2, "序列头变化必须切成两段");

        let p1 = dir.join("out_p001.flv");
        let p2 = dir.join("out_p002.flv");
        assert!(p1.exists() && p2.exists(), "两段文件都要落盘");
        assert!(!outp.exists(), "多段时不应该再写单文件");

        let (_, ts1, script1, bodies1) = read_back(&p1);
        let (_, ts2, script2, bodies2) = read_back(&p2);
        assert_eq!(ts1[1], 0);
        assert_eq!(ts2[1], 0, "第二段的时间戳必须从 0 重新开始");
        assert!(
            script1.is_some() && script2.is_some(),
            "每段都要有自己的元数据"
        );
        // 第二段开头必须是新的序列头，而不是旧的
        assert_eq!(bodies2[1].as_slice(), hdr_b);
        assert!(
            !bodies2.iter().any(|b| b.as_slice() == hdr_a),
            "第二段不该混进旧 header"
        );
        assert!(bodies1.iter().any(|b| b.as_slice() == hdr_a));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 中间夹了垃圾字节时要能重同步，修完的 tag 数与没夹垃圾时一致
    #[test]
    fn resyncs_after_garbage() {
        let key = [0x17u8, 0x01, 0x00, 0x21];
        let clean = build(&[
            (TAG_VIDEO, &[0x17, 0x00, 0x00, 0x00, 0x01], 0),
            (TAG_VIDEO, &key, 0),
            (TAG_VIDEO, &[0x17, 0x01, 0x00, 0x22], 40),
            (TAG_VIDEO, &[0x17, 0x01, 0x00, 0x23], 80),
        ]);
        // 在第一个视频 tag 之后插入 64 字节垃圾
        let insert_at = 13 + 11 + 5 + 4;
        let mut broken = clean[..insert_at].to_vec();
        broken.extend(std::iter::repeat(0x5A).take(64));
        broken.extend_from_slice(&clean[insert_at..]);

        let dir = tmpdir("rs_autofix_resync");
        let a = dir.join("clean.flv");
        let b = dir.join("broken.flv");
        std::fs::write(&a, &clean).unwrap();
        std::fs::write(&b, &broken).unwrap();

        let ra = fix_file(&a, &dir.join("a.flv")).unwrap();
        let rb = fix_file(&b, &dir.join("b.flv")).unwrap();

        assert_eq!(rb.segments.len(), 1);
        assert!(rb.resyncs >= 1, "必须发生过重同步，实际 {}", rb.resyncs);
        assert_eq!(rb.tags_in, ra.tags_in, "重同步后 tag 数应与干净文件一致");
        assert!(ra.skipped_bytes == 0 && rb.skipped_bytes >= 64);

        let (types_a, ts_a, _, _) = read_back(&dir.join("a.flv"));
        let (types_b, ts_b, _, _) = read_back(&dir.join("b.flv"));
        assert_eq!(types_a, types_b);
        assert_eq!(ts_a, ts_b);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 贴近 B 站真实样本：EcmaArray + keyframes（spacer 是上千个 NaN）
    /// + 嵌套 EcmaArray + Date。这类文件曾经被判成「解析不了」。
    #[test]
    fn rewrites_realistic_bilibili_metadata() {
        let spacer: Vec<Value> = (0..2000).map(|_| Value::Number(f64::NAN)).collect();
        let meta = metadata_body(vec![
            ("duration".to_string(), Value::Number(999.0)),
            ("videodatarate".to_string(), Value::Number(1.0)),
            ("filesize".to_string(), Value::Number(0.0)),
            (
                "keyframes".to_string(),
                Value::Object(vec![
                    (
                        "times".to_string(),
                        Value::StrictArray(vec![Value::Number(0.0), Value::Number(0.5)]),
                    ),
                    (
                        "filepositions".to_string(),
                        Value::StrictArray(vec![
                            Value::Number(115_102.0),
                            Value::Number(409_319.0),
                        ]),
                    ),
                    ("spacer".to_string(), Value::StrictArray(spacer)),
                ]),
            ),
            (
                "BililiveRecorder".to_string(),
                Value::EcmaArray(vec![
                    ("RoomId".to_string(), Value::String("26481217".to_string())),
                    ("StartTime".to_string(), Value::Date(1_756_305_353_871.0, 0)),
                ]),
            ),
        ]);

        let src = build(&[
            (TAG_SCRIPT, &meta, 0),
            (TAG_VIDEO, &[0x17, 0x00, 0x00, 0x00, 0x01], 0),
            (TAG_VIDEO, &[0x17, 0x01, 0x00, 0x01], 0),
            (TAG_VIDEO, &[0x17, 0x01, 0x00, 0x02], 500),
            (TAG_VIDEO, &[0x17, 0x01, 0x00, 0x03], 1000),
        ]);
        let dir = tmpdir("rs_autofix_bili");
        let inp = dir.join("in.flv");
        let outp = dir.join("out.flv");
        std::fs::write(&inp, &src).unwrap();

        let report = fix_file(&inp, &outp).unwrap();
        assert_eq!(report.segments.len(), 1);
        assert_eq!(report.segments[0].metadata, MetaOutcome::Rewritten);
        assert_eq!(report.duration_ms, 1000);

        let (_, _, script, _) = read_back(&outp);
        let meta = amf::parse_metadata_exact(&script.unwrap()).expect("输出元数据必须自洽");
        let Value::EcmaArray(fields) = meta else {
            panic!("不是 ECMA 数组")
        };
        assert!(
            !fields.iter().any(|(k, _)| k == "keyframes"),
            "keyframes 必须删掉"
        );
        assert!(!fields.iter().any(|(k, _)| k == "filesize"));
        assert_eq!(
            fields
                .iter()
                .find(|(k, _)| k == "duration")
                .map(|(_, v)| v.clone()),
            Some(Value::Number(1.0))
        );
        let nested = fields
            .iter()
            .find(|(k, _)| k == "BililiveRecorder")
            .map(|(_, v)| v.clone());
        assert!(
            matches!(nested, Some(Value::EcmaArray(ref f)) if f.iter().any(|(k, _)| k == "StartTime")),
            "嵌套的 BililiveRecorder 字段丢了"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 元数据解析不了时必须原样写回
    #[test]
    fn keeps_unparsable_metadata() {
        let raw: &[u8] = b"onMetaData-not-amf";
        let src = build(&[(TAG_SCRIPT, raw, 0), (TAG_VIDEO, &[0x17, 0x00], 10)]);
        let dir = tmpdir("rs_autofix_keep");
        let inp = dir.join("in.flv");
        let outp = dir.join("out.flv");
        std::fs::write(&inp, &src).unwrap();

        let report = fix_file(&inp, &outp).unwrap();
        assert_eq!(report.segments[0].metadata, MetaOutcome::Kept);
        let (_, _, script, _) = read_back(&outp);
        assert_eq!(script.unwrap(), raw);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 没有元数据时补一份最小的
    #[test]
    fn creates_metadata_when_missing() {
        let src = build(&[
            (TAG_VIDEO, &[0x17, 0x00], 0),
            (TAG_VIDEO, &[0x17, 0x01, 0x01], 40),
        ]);
        let dir = tmpdir("rs_autofix_create");
        let inp = dir.join("in.flv");
        let outp = dir.join("out.flv");
        std::fs::write(&inp, &src).unwrap();

        let report = fix_file(&inp, &outp).unwrap();
        assert_eq!(report.segments[0].metadata, MetaOutcome::Created);
        let (_, _, script, _) = read_back(&outp);
        let meta = amf::parse_metadata_exact(&script.unwrap()).unwrap();
        let Value::EcmaArray(fields) = meta else {
            panic!("不是 ECMA 数组")
        };
        assert!(fields.iter().any(|(k, _)| k == "duration"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn refuses_same_path() {
        let dir = tmpdir("rs_autofix_same");
        let f = dir.join("a.flv");
        std::fs::write(&f, build(&[(TAG_VIDEO, &[0x17, 0x00], 0)])).unwrap();
        let err = fix_file(&f, &f).unwrap_err();
        assert!(err.contains("同一个文件"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
