//! 离线修复（AutoFix 第一版骨架）。
//!
//! 只做「不改编码、只动容器层」的修复，对应官方 ToolBox 里 Fix 的前半段：
//!
//! 1. **重复的序列头**：同一份 SPS/PPS（或 AAC config）被反复写进同一个文件。
//!    部分播放器中途重新初始化解码器，表现就是花屏一下。这里只保留第一次出现的。
//! 2. **完全重复的包**：网络重传会让同一个 tag 连写两遍，muxer 会报时间戳冲突。
//!    判定标准与 C# `RemoveDuplicatedChunkRule` 一致——类型、时间戳、内容全等才算。
//! 3. **时间戳跳变 / 回退**：复用 `TsFixer`，与录制侧同一套逻辑，保证「改出来的文件」
//!    和「新录出来的文件」行为一致。
//!
//! 刻意**还没做**的（做完才算 C# Fix 的等价物，也是后续要补的）：
//!
//! - 重算 `onMetaData` 里的 `duration` / `filesize` / `keyframes`：需要先解析 AMF0，
//!   而当前文件里没有 AMF 编解码，硬编一个够用的版本约 150 行。
//! - 序列头变化时切文件：修出来的目标是一个文件，切成多个得由调用方决定命名。
//! - 损坏 tag 的跳过与重同步：现在 `data_size` 离谱时仍然会尝试分配，属于待加固项。

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;

use crate::flv::{
    is_aac_sequence_header, is_avc_sequence_header, write_tag, FlvReader, TsFixer, TAG_AUDIO,
    TAG_VIDEO,
};

/// 修复结果。数字全部来自实际处理，不给估算值。
#[derive(Debug, Default, Clone)]
pub struct FixReport {
    /// 读到的 tag 总数（含被丢弃的）
    pub tags_in: u64,
    /// 写出的 tag 总数
    pub tags_out: u64,
    /// 丢弃的完全重复包
    pub duplicate_chunks: u64,
    /// 丢弃的重复序列头
    pub duplicate_headers: u64,
    /// 修正的时间戳跳变次数
    pub timestamp_jumps: u32,
    /// 输入字节数
    pub bytes_in: u64,
    /// 输出字节数
    pub bytes_out: u64,
    /// 输出文件的最后一个音视频时间戳（毫秒）
    pub last_timestamp_ms: u32,
}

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
    let fin = File::open(input).map_err(|e| format!("打开输入失败: {e}"))?;
    let mut reader =
        FlvReader::new(BufReader::with_capacity(1 << 20, fin)).map_err(|e| format!("{e}"))?;

    let fout = File::create(output).map_err(|e| format!("创建输出失败: {e}"))?;
    let mut out = BufWriter::with_capacity(1 << 20, fout);
    out.write_all(&reader.header).map_err(|e| format!("写 FLV 头失败: {e}"))?;

    let mut report = FixReport { bytes_in, ..Default::default() };
    let mut fixer = TsFixer::new();
    // 上一个写出去的 tag，用于识别完全重复的包
    let mut prev: Option<(u8, u32, Vec<u8>)> = None;
    // 上一份序列头，用于识别重复
    let mut last_video_header: Option<Vec<u8>> = None;
    let mut last_audio_header: Option<Vec<u8>> = None;

    loop {
        let (h, body) = match reader.read_tag() {
            Ok(v) => v,
            // 正常读完和文件尾部被截断在这里同形，都按「到此为止」处理
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("读 tag 失败（已处理 {} 个）: {e}", report.tags_in)),
        };
        report.tags_in += 1;

        if h.tag_type == TAG_VIDEO && is_avc_sequence_header(&body) {
            if last_video_header.as_ref().is_some_and(|b| *b == body) {
                report.duplicate_headers += 1;
                continue;
            }
            last_video_header = Some(body.clone());
        } else if h.tag_type == TAG_AUDIO && is_aac_sequence_header(&body) {
            if last_audio_header.as_ref().is_some_and(|b| *b == body) {
                report.duplicate_headers += 1;
                continue;
            }
            last_audio_header = Some(body.clone());
        }

        if let Some((ptype, pts, pbody)) = &prev {
            if *ptype == h.tag_type && *pts == h.timestamp && *pbody == body {
                report.duplicate_chunks += 1;
                continue;
            }
        }

        let ts = fixer.fix(h.tag_type, h.timestamp);
        write_tag(&mut out, h.tag_type, &body, ts).map_err(|e| format!("写 tag 失败: {e}"))?;
        report.tags_out += 1;
        if h.tag_type != crate::flv::TAG_SCRIPT {
            report.last_timestamp_ms = ts;
        }
        prev = Some((h.tag_type, h.timestamp, body));
    }

    out.flush().map_err(|e| format!("落盘失败: {e}"))?;
    report.timestamp_jumps = fixer.jumps();
    report.bytes_out = std::fs::metadata(output).map_err(|e| format!("统计输出大小失败: {e}"))?.len();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flv::TAG_SCRIPT;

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

    fn read_back(path: &Path) -> (Vec<u8>, Vec<u64>) {
        let f = File::open(path).unwrap();
        let mut r = FlvReader::new(BufReader::new(f)).unwrap();
        let mut types = Vec::new();
        let mut ts = Vec::new();
        loop {
            match r.read_tag() {
                Ok((h, _body)) => {
                    types.push(h.tag_type);
                    ts.push(h.timestamp as u64);
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("{e}"),
            }
        }
        (types, ts)
    }

    /// 重复头 + 重复包 + 跳变，三件事必须在一次修复里全部生效
    #[test]
    fn fixes_duplicates_and_jumps() {
        let hdr_a: &[u8] = &[0x17, 0x00, 0x00, 0x00, 0x00, 0xAA];
        let hdr_audio: &[u8] = &[0xAF, 0x00, 0x12, 0x10];
        let key: &[u8] = &[0x17, 0x01, 0x00, 0x11, 0x22];
        let key2: &[u8] = &[0x17, 0x01, 0x00, 0x33, 0x44];

        let src = build(&[
            (TAG_SCRIPT, b"onMetaData", 0),
            (TAG_VIDEO, hdr_a, 500_000),
            (TAG_VIDEO, key, 500_000),
            // 同一份视频序列头再来一次：应当被丢
            (TAG_VIDEO, hdr_a, 500_000),
            // 与上一个视频包类型、时间戳、内容全等：应当被丢
            (TAG_VIDEO, key, 500_000),
            // 跳变 +600ms：应当被拉平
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
        assert_eq!(report.tags_out, 6);
        assert_eq!(report.timestamp_jumps, 1, "只有 500_600 那次算跳变");
        assert_eq!(report.bytes_in, src.len() as u64);

        let (types, ts) = read_back(&outp);
        assert_eq!(types.len(), 6);
        // script tag 的 0 不在音视频时间轴上，从第一个音视频 tag 开始看
        assert_eq!(ts[1], 0);
        // 严格递增，没有把 600ms 的跳变带出来
        assert!(ts[1..].windows(2).all(|w| w[0] < w[1]), "时间戳必须严格递增: {ts:?}");
        assert_eq!(*ts.last().unwrap(), report.last_timestamp_ms as u64);
        assert!(report.last_timestamp_ms < 100, "跳变后不应再出现几百毫秒: {ts:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 输入输出同路径必须被拒绝，否则会边读边写毁掉源文件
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
