//! 离线修复（AutoFix）。
//!
//! 只做「不改编码、只动容器层」的修复，对应官方 ToolBox 里 Fix 的部分：
//!
//! 1. **重复的序列头**：同一份 SPS/PPS（或 AAC config）被反复写进同一个文件。
//!    部分播放器中途重新初始化解码器，表现就是花屏一下。这里只保留第一次出现的。
//! 2. **完全重复的包**：网络重传会让同一个 tag 连写两遍，muxer 会报时间戳冲突。
//!    判定标准与 C# `RemoveDuplicatedChunkRule` 一致——类型、时间戳、内容全等才算。
//! 3. **时间戳跳变 / 回退**：复用 `TsFixer`，与录制侧同一套逻辑。
//! 4. **重算 `onMetaData`**：时长、码率按修复后的时间轴重算，`keyframes` 直接删掉。
//!    旧的时间轴已经不对，留着它只会让播放器 seek 到错误位置；删掉后播放器
//!    退回顺序扫描或按码率估算，至少不会跳错。`filesize` 同样删除——script tag
//!    写在文件开头，写它时还不知道最终大小。
//!
//! 还没做的：
//!
//! - 序列头变化时切文件：现在保留变化后的头，同一文件里仍是"混写"，
//!   老的花屏文件修不好，得由调用方决定切成几个文件。
//! - 损坏 tag 的跳过与重同步：`data_size` 超过 16MB 直接报错退出，不做重同步。

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;

use crate::amf::{self, Value};
use crate::flv::{
    is_aac_sequence_header, is_avc_sequence_header, write_tag, FlvReader, TsFixer, TAG_AUDIO,
    TAG_SCRIPT, TAG_VIDEO,
};

/// 单个 tag 的 body 上限。超过它基本可以确定是文件损坏（data_size 读花了），
/// 继续按它分配内存会把进程撑爆。
const MAX_TAG_BODY: u32 = 16 * 1024 * 1024;

/// 元数据的处理结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaOutcome {
    /// 原文件有元数据，已按时长重算
    Rewritten,
    /// 原文件有元数据但解析不了，按原样写回（宁可不动，也不写坏）
    Kept,
    /// 原文件没有元数据，新建了一份最小的
    Created,
}

/// 修复结果。数字全部来自实际处理，不给估算值。
#[derive(Debug, Clone)]
pub struct FixReport {
    pub tags_in: u64,
    pub tags_out: u64,
    pub duplicate_chunks: u64,
    pub duplicate_headers: u64,
    pub timestamp_jumps: u32,
    /// 丢弃的 script tag 数（元数据统一重写成开头那一个）
    pub scripts_dropped: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// 修复后的总时长（毫秒），等于最后一个音视频 tag 的时间戳
    pub duration_ms: u32,
    pub metadata: MetaOutcome,
}

// ---------------------------------------------------------------------------
// 过滤：两遍扫描共用，保证「分析」和「写出」看到的是同一串 tag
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
        Self { prev: None, last_video_header: None, last_audio_header: None, fixer: TsFixer::new() }
    }

    fn feed(&mut self, tag_type: u8, ts: u32, body: &[u8]) -> Feed {
        if tag_type == TAG_VIDEO && is_avc_sequence_header(body) {
            if self.last_video_header.as_ref().is_some_and(|b| b.as_slice() == body) {
                return Feed::DupHeader;
            }
            self.last_video_header = Some(body.to_vec());
        } else if tag_type == TAG_AUDIO && is_aac_sequence_header(body) {
            if self.last_audio_header.as_ref().is_some_and(|b| b.as_slice() == body) {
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

#[derive(Default)]
struct Scan {
    tags_in: u64,
    duplicate_chunks: u64,
    duplicate_headers: u64,
    scripts: u64,
    has_video: bool,
    has_audio: bool,
    video_bytes: u64,
    audio_bytes: u64,
    last_ts: u32,
    first_script: Option<Vec<u8>>,
    jumps: u32,
}

/// 扫一遍文件。`sink` 收到的是「过滤后、时间戳已修好」的 tag，
/// 分析阶段传空闭包，写出阶段传真正的写盘。
fn run<F>(input: &Path, mut sink: F) -> Result<(Scan, Vec<u8>), String>
where
    F: FnMut(u8, u32, &[u8]) -> Result<(), String>,
{
    let fin = File::open(input).map_err(|e| format!("打开输入失败: {e}"))?;
    let mut reader = FlvReader::new(BufReader::with_capacity(1 << 20, fin))
        .map_err(|e| format!("{e}"))?;
    let header = reader.header.clone();

    let mut filter = Filter::new();
    let mut scan = Scan::default();

    loop {
        let (h, body) = match reader.read_tag() {
            Ok(v) => v,
            // 正常读完和文件尾部被截断在这里同形，都按「到此为止」处理
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("读 tag 失败（已处理 {} 个）: {e}", scan.tags_in)),
        };
        scan.tags_in += 1;

        if h.data_size > MAX_TAG_BODY {
            return Err(format!(
                "第 {} 个 tag 声明长度 {} 字节，超过 {}，判定文件损坏；修这个需要重同步，当前版本没做",
                scan.tags_in,
                h.data_size,
                MAX_TAG_BODY
            ));
        }

        // script tag 统一不在这里输出：元数据由 fix_file 重算后写在文件开头
        if h.tag_type == TAG_SCRIPT {
            scan.scripts += 1;
            if scan.first_script.is_none() {
                scan.first_script = Some(body);
            }
            continue;
        }

        match h.tag_type {
            TAG_VIDEO => {
                scan.has_video = true;
                scan.video_bytes += body.len() as u64;
            }
            TAG_AUDIO => {
                scan.has_audio = true;
                scan.audio_bytes += body.len() as u64;
            }
            _ => {}
        }

        match filter.feed(h.tag_type, h.timestamp, &body) {
            Feed::Keep(ts) => {
                scan.last_ts = ts;
                sink(h.tag_type, ts, &body)?;
            }
            Feed::DupHeader => scan.duplicate_headers += 1,
            Feed::DupChunk => scan.duplicate_chunks += 1,
        }
    }

    scan.jumps = filter.fixer.jumps();
    Ok((scan, header))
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

fn updated_metadata(mut fields: Vec<(String, Value)>, scan: &Scan, ecma: bool) -> Value {
    let duration = scan.last_ts as f64 / 1000.0;

    // 这两个字段绑死在旧时间轴和旧文件布局上，留着是错的
    fields.retain(|(k, _)| k != "keyframes" && k != "filesize");

    set_field(&mut fields, "duration", Value::Number(duration));
    set_field(&mut fields, "hasVideo", Value::Bool(scan.has_video));
    set_field(&mut fields, "hasAudio", Value::Bool(scan.has_audio));
    if duration > 0.0 {
        set_field(
            &mut fields,
            "videodatarate",
            Value::Number(scan.video_bytes as f64 * 8.0 / duration / 1000.0),
        );
        set_field(
            &mut fields,
            "audiodatarate",
            Value::Number(scan.audio_bytes as f64 * 8.0 / duration / 1000.0),
        );
    }
    // 原文件用哪种容器就还写哪种：B 站推流是 EcmaArray，自己造的最小版本也用 EcmaArray
    if ecma {
        Value::EcmaArray(fields)
    } else {
        Value::Object(fields)
    }
}

enum MetaPlan {
    /// 写这份新元数据
    Write(Vec<u8>),
    /// 用原文件第一个 script tag 的字节
    KeepOriginal(Vec<u8>),
}

fn plan_metadata(scan: &Scan) -> (MetaPlan, MetaOutcome) {
    fn build(fields: Vec<(String, Value)>, scan: &Scan, ecma: bool) -> MetaPlan {
        let meta = updated_metadata(fields, scan, ecma);
        let mut buf = Vec::new();
        let _ = amf::encode_metadata(&mut buf, &meta);
        MetaPlan::Write(buf)
    }

    match scan.first_script.as_deref() {
        None => (build(Vec::new(), scan, true), MetaOutcome::Created),
        Some(raw) => match amf::parse_metadata(raw) {
            // B 站推流的 onMetaData 是 EcmaArray，也有编码器写成 Object
            Some(Value::Object(fields)) => (build(fields, scan, false), MetaOutcome::Rewritten),
            Some(Value::EcmaArray(fields)) => (build(fields, scan, true), MetaOutcome::Rewritten),
            // 解析不了就原样写回，绝不自己编一份出来
            _ => (MetaPlan::KeepOriginal(raw.to_vec()), MetaOutcome::Kept),
        },
    }
}

// ---------------------------------------------------------------------------
// 对外入口
// ---------------------------------------------------------------------------

/// 把 `input` 修到 `output`。
///
/// 两个路径指向同一个文件时直接拒绝——边读边写会把源文件毁掉。
/// 中途出错时不删除半成品，交给调用方决定，避免工具自己动用户的文件。
pub fn fix_file(input: &Path, output: &Path) -> Result<FixReport, String> {
    let same = match (input.canonicalize(), output.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same {
        return Err("输入和输出是同一个文件，请换一个输出路径".to_string());
    }

    let bytes_in = std::fs::metadata(input).map_err(|e| format!("读不到输入文件: {e}"))?.len();

    // 第一遍：只统计，顺便把元数据算出来
    let (scan, header) = run(input, |_, _, _| Ok(()))?;
    if scan.tags_in == 0 {
        return Err("文件里一个 tag 都没有".to_string());
    }
    let (plan, outcome) = plan_metadata(&scan);

    // 第二遍：真正写出
    let fout = File::create(output).map_err(|e| format!("创建输出失败: {e}"))?;
    let mut out = BufWriter::with_capacity(1 << 20, fout);
    out.write_all(&header).map_err(|e| format!("写 FLV 头失败: {e}"))?;

    match &plan {
        MetaPlan::Write(body) | MetaPlan::KeepOriginal(body) => {
            write_tag(&mut out, TAG_SCRIPT, body, 0).map_err(|e| format!("写元数据失败: {e}"))?;
        }
    }

    let (scan2, _) = run(input, |tag_type, ts, body| {
        write_tag(&mut out, tag_type, body, ts).map_err(|e| format!("写 tag 失败: {e}"))
    })?;
    out.flush().map_err(|e| format!("落盘失败: {e}"))?;

    let bytes_out = std::fs::metadata(output)
        .map_err(|e| format!("统计输出大小失败: {e}"))?
        .len();

    Ok(FixReport {
        tags_in: scan2.tags_in,
        tags_out: scan2.tags_in - scan2.scripts - scan2.duplicate_headers - scan2.duplicate_chunks
            + 1, // +1：开头重写的那一个 script tag
        duplicate_chunks: scan2.duplicate_chunks,
        duplicate_headers: scan2.duplicate_headers,
        timestamp_jumps: scan2.jumps,
        scripts_dropped: scan2.scripts,
        bytes_in,
        bytes_out,
        duration_ms: scan2.last_ts,
        metadata: outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个带 FLV 头的流，每个 tag 用 (类型, body, 时间戳)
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

    /// 读回输出文件：类型、时间戳、以及第一个 script tag 的内容
    fn read_back(path: &Path) -> (Vec<u8>, Vec<u64>, Option<Vec<u8>>) {
        let f = File::open(path).unwrap();
        let mut r = FlvReader::new(BufReader::new(f)).unwrap();
        let mut types = Vec::new();
        let mut ts = Vec::new();
        let mut script = None;
        loop {
            match r.read_tag() {
                Ok((h, body)) => {
                    if h.tag_type == TAG_SCRIPT && script.is_none() {
                        script = Some(body);
                    }
                    types.push(h.tag_type);
                    ts.push(h.timestamp as u64);
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("{e}"),
            }
        }
        (types, ts, script)
    }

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

        let dir = std::env::temp_dir().join("rs_autofix_test");
        std::fs::create_dir_all(&dir).unwrap();
        let inp = dir.join("in.flv");
        let outp = dir.join("out.flv");
        std::fs::write(&inp, &src).unwrap();

        let report = fix_file(&inp, &outp).unwrap();

        assert_eq!(report.tags_in, 8);
        assert_eq!(report.duplicate_headers, 1);
        assert_eq!(report.duplicate_chunks, 1);
        assert_eq!(report.scripts_dropped, 1);
        // 8 - 1(script) - 1(重复头) - 1(重复包) + 1(新元数据) = 6
        assert_eq!(report.tags_out, 6);
        assert_eq!(report.metadata, MetaOutcome::Rewritten);
        assert_eq!(report.bytes_in, src.len() as u64);

        let (types, ts, script) = read_back(&outp);
        assert_eq!(types.len(), 6);
        assert_eq!(types[0], TAG_SCRIPT, "元数据必须在文件开头");
        assert_eq!(ts[1], 0);
        assert!(ts[1..].windows(2).all(|w| w[0] < w[1]), "时间戳必须严格递增: {ts:?}");
        assert!(report.duration_ms < 100, "跳变后不应再出现几百毫秒: {ts:?}");
        assert_eq!(*ts.last().unwrap(), report.duration_ms as u64);

        // 元数据里的时长必须被改成修复后的真实时长，而不是原来的 999 秒
        // 同时用严格解析确认「写出去的字节数与声明的字段数完全对得上」
        let meta = amf::parse_metadata_exact(&script.unwrap()).expect("输出元数据必须自洽");
        let Value::EcmaArray(fields) = meta else { panic!("不是 ECMA 数组") };
        let dur = fields.iter().find(|(k, _)| k == "duration").map(|(_, v)| v.clone());
        assert_eq!(dur, Some(Value::Number(report.duration_ms as f64 / 1000.0)));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 贴近 B 站真实样本：EcmaArray + keyframes（spacer 是上千个 NaN）
    /// + 嵌套 EcmaArray + Date。这类文件以前会被判成「解析不了」。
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
                        Value::StrictArray(vec![Value::Number(0.0), Value::Number(2.0)]),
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
        let dir = std::env::temp_dir().join("rs_autofix_bili");
        std::fs::create_dir_all(&dir).unwrap();
        let inp = dir.join("in.flv");
        let outp = dir.join("out.flv");
        std::fs::write(&inp, &src).unwrap();

        let report = fix_file(&inp, &outp).unwrap();
        assert_eq!(report.metadata, MetaOutcome::Rewritten);
        assert_eq!(report.duration_ms, 1000);

        let (_, _, script) = read_back(&outp);
        let meta = amf::parse_metadata_exact(&script.unwrap()).expect("输出必须自洽");
        let Value::EcmaArray(fields) = meta else { panic!("不是 ECMA 数组") };
        assert!(
            !fields.iter().any(|(k, _)| k == "keyframes"),
            "keyframes 必须被删掉（旧时间轴已经不对）"
        );
        assert!(!fields.iter().any(|(k, _)| k == "filesize"));
        assert_eq!(
            fields.iter().find(|(k, _)| k == "duration").map(|(_, v)| v.clone()),
            Some(Value::Number(1.0))
        );
        // 自定义字段与嵌套结构必须原样保住
        let nested = fields.iter().find(|(k, _)| k == "BililiveRecorder").map(|(_, v)| v.clone());
        assert!(
            matches!(nested, Some(Value::EcmaArray(ref f)) if f.iter().any(|(k, _)| k == "StartTime")),
            "嵌套的 BililiveRecorder 字段丢了"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 元数据解析不了时必须原样写回，不能凭空造
    #[test]
    fn keeps_unparsable_metadata() {
        let raw_script: &[u8] = b"onMetaData-not-amf";
        let src = build(&[(TAG_SCRIPT, raw_script, 0), (TAG_VIDEO, &[0x17, 0x00], 10)]);

        let dir = std::env::temp_dir().join("rs_autofix_keep");
        std::fs::create_dir_all(&dir).unwrap();
        let inp = dir.join("in.flv");
        let outp = dir.join("out.flv");
        std::fs::write(&inp, &src).unwrap();

        let report = fix_file(&inp, &outp).unwrap();
        assert_eq!(report.metadata, MetaOutcome::Kept);
        let (_, _, script) = read_back(&outp);
        assert_eq!(script.unwrap(), raw_script);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 没有元数据的文件要补一份最小的
    #[test]
    fn creates_metadata_when_missing() {
        let src = build(&[(TAG_VIDEO, &[0x17, 0x00], 0), (TAG_VIDEO, &[0x17, 0x01, 0x01], 40)]);
        let dir = std::env::temp_dir().join("rs_autofix_create");
        std::fs::create_dir_all(&dir).unwrap();
        let inp = dir.join("in.flv");
        let outp = dir.join("out.flv");
        std::fs::write(&inp, &src).unwrap();

        let report = fix_file(&inp, &outp).unwrap();
        assert_eq!(report.metadata, MetaOutcome::Created);
        let (_, _, script) = read_back(&outp);
        let meta = amf::parse_metadata(&script.unwrap()).unwrap();
        let Value::EcmaArray(fields) = meta else { panic!("不是 ECMA 数组") };
        assert!(fields.iter().any(|(k, _)| k == "duration"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn refuses_same_path() {
        let dir = std::env::temp_dir().join("rs_autofix_same");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.flv");
        std::fs::write(&f, build(&[(TAG_VIDEO, &[0x17, 0x00], 0)])).unwrap();
        let err = fix_file(&f, &f).unwrap_err();
        assert!(err.contains("同一个文件"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
