//! 极简 FLV 解析与时间戳修复。
//!
//! 只做录制分段必需的那点事：按 tag 边界读、认关键帧、认序列头、修时间戳。
//! 不解释 tag 内部语义。
//!
//! - [`mod.rs`]：常量、tag 读写、关键帧/序列头判定、流读取
//! - [`fix`]：`TsFixer`，跳变/回退的时间戳重排（录制与离线修复共用）
//!
//! 序列头判定同时支持 AVC 与 HEVC：只认 AVC 会让 HEVC 房间在切片后丢掉 hvcC。

use std::io::{self, Read};

mod fix;
pub use fix::TsFixer;

pub const TAG_AUDIO: u8 = 8;
pub const TAG_VIDEO: u8 = 9;
pub const TAG_SCRIPT: u8 = 18;

/// FLV 文件头 9 字节 + 第一个 PreviousTagSize（4 字节）
pub const FLV_HEADER_LEN: usize = 13;
/// tag header 11 字节
pub const TAG_HEADER_LEN: usize = 11;

#[derive(Debug, Clone, Copy)]
pub struct TagHeader {
    pub tag_type: u8,
    pub data_size: u32,
    pub timestamp: u32,
    /// 读出但不用：FLV 的 stream_id 恒为 0，重写时固定写 0
    #[allow(dead_code)]
    pub stream_id: u32,
}

impl TagHeader {
    pub fn parse(b: &[u8; TAG_HEADER_LEN]) -> TagHeader {
        TagHeader {
            tag_type: b[0] & 0x1F,
            data_size: ((b[1] as u32) << 16) | ((b[2] as u32) << 8) | (b[3] as u32),
            // FLV 的时间戳是 3 字节 ms + 1 字节高 8 位
            timestamp: ((b[7] as u32) << 24)
                | ((b[4] as u32) << 16)
                | ((b[5] as u32) << 8)
                | (b[6] as u32),
            stream_id: ((b[8] as u32) << 16) | ((b[9] as u32) << 8) | (b[10] as u32),
        }
    }
}

/// 把 tag 原样写到 out，时间戳用传入的 ts（用于切段时整体平移）
pub fn write_tag(out: &mut impl io::Write, tag_type: u8, body: &[u8], ts: u32) -> io::Result<()> {
    let size = body.len() as u32;
    let mut h = [0u8; TAG_HEADER_LEN];
    h[0] = tag_type;
    h[1] = (size >> 16) as u8;
    h[2] = (size >> 8) as u8;
    h[3] = size as u8;
    h[4] = (ts >> 16) as u8;
    h[5] = (ts >> 8) as u8;
    h[6] = ts as u8;
    h[7] = (ts >> 24) as u8;
    // stream_id 恒为 0
    out.write_all(&h)?;
    out.write_all(body)?;
    // PreviousTagSize = 11 + data_size
    out.write_all(&(size + TAG_HEADER_LEN as u32).to_be_bytes())?;
    Ok(())
}

/// 视频关键帧：FrameType(高 4 位) == 1
pub fn is_video_keyframe(body: &[u8]) -> bool {
    !body.is_empty() && (body[0] >> 4) == 1
}

/// AVC 序列头（SPS/PPS）：CodecID==7 且 AVCPacketType==0
pub fn is_avc_sequence_header(body: &[u8]) -> bool {
    body.len() >= 2 && (body[0] & 0x0F) == 7 && body[1] == 0
}

/// HEVC 序列头（hvcC）：CodecID==12 且 HEVCPacketType==0
///
/// B 站 HEVC 流的视频 tag 首字节是 `0x1C`（关键帧 + CodecID 12）。
/// 漏判它的后果不是画面出错，而是**新切片开头没有配置块**——播放器建不起解码器，
/// 整段黑屏。2026-12-13 双吉堡堡那三片就是这么废掉的。
pub fn is_hevc_sequence_header(body: &[u8]) -> bool {
    body.len() >= 2 && (body[0] & 0x0F) == 12 && body[1] == 0
}

/// 视频序列头，AVC 或 HEVC 都算。
///
/// 凡是要「缓存并补发视频配置块」的地方都应该用它：
/// 只认 AVC 的话，HEVC 房间的序列头会一路漏过去，切段后新文件就没有 hvcC。
pub fn is_video_sequence_header(body: &[u8]) -> bool {
    is_avc_sequence_header(body) || is_hevc_sequence_header(body)
}

/// AAC 序列头：SoundFormat==10 且 AACPacketType==0
pub fn is_aac_sequence_header(body: &[u8]) -> bool {
    body.len() >= 2 && (body[0] >> 4) == 10 && body[1] == 0
}

/// 关键帧里是否同时带 Annex-B 起始码的 SPS(0x67) 与 PPS(0x68)。
///
/// 用来识别「裸流」直播间：这种流会周期性重发同一套参数集，
/// 按序列头变化切段只会把文件切碎，官方 `FlvProcessorDisableSplitOnH264AnnexB` 就是为此。
/// 只认 00 00 01 前缀，不用 00 00 00 01，避免把普通码流数据误判成起始码。
pub fn has_annexb_sps_pps(body: &[u8]) -> bool {
    let (mut sps, mut pps) = (false, false);
    let mut i = 0;
    while i + 4 <= body.len() {
        if body[i] == 0 && body[i + 1] == 0 && body[i + 2] == 1 {
            match body[i + 3] & 0x1F {
                7 => sps = true,
                8 => pps = true,
                _ => {}
            }
            if sps && pps {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// 逐 tag 读 FLV 流
pub struct FlvReader<R: Read> {
    inner: R,
    /// 流开头的 13 字节，切新段时要原样重发
    pub header: Vec<u8>,
}

impl<R: Read> FlvReader<R> {
    pub fn new(mut inner: R) -> io::Result<Self> {
        let mut header = vec![0u8; FLV_HEADER_LEN];
        inner.read_exact(&mut header)?;
        if &header[0..3] != b"FLV" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("不是 FLV 流，开头是 {:02X?}", &header[0..3]),
            ));
        }
        Ok(Self { inner, header })
    }

    /// 读一个完整 tag 的 body。返回 (header, body)。
    /// 流断在半截时返回 UnexpectedEof，调用方按"连接断开"处理。
    pub fn read_tag(&mut self) -> io::Result<(TagHeader, Vec<u8>)> {
        let mut hb = [0u8; TAG_HEADER_LEN];
        self.inner.read_exact(&mut hb)?;
        let h = TagHeader::parse(&hb);
        let mut body = vec![0u8; h.data_size as usize];
        if !body.is_empty() {
            self.inner.read_exact(&mut body)?;
        }
        // PreviousTagSize，读掉但不校验
        let mut prev = [0u8; 4];
        self.inner.read_exact(&mut prev)?;
        Ok((h, body))
    }

    /// 原始版本的读法：把 11 字节 tag header + body + PreviousTagSize 一起交出来。
    /// 「原始数据」模式用它，写盘时直接 write_all，一个字节都不重写。
    pub fn read_tag_bytes(&mut self) -> io::Result<(TagHeader, Vec<u8>, Vec<u8>)> {
        let mut hb = [0u8; TAG_HEADER_LEN];
        self.inner.read_exact(&mut hb)?;
        let h = TagHeader::parse(&hb);
        let mut body = vec![0u8; h.data_size as usize];
        if !body.is_empty() {
            self.inner.read_exact(&mut body)?;
        }
        let mut prev = [0u8; 4];
        self.inner.read_exact(&mut prev)?;
        let mut raw = Vec::with_capacity(TAG_HEADER_LEN + body.len() + 4);
        raw.extend_from_slice(&hb);
        raw.extend_from_slice(&body);
        raw.extend_from_slice(&prev);
        Ok((h, body, raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_roundtrip() {
        let mut buf = Vec::new();
        // 0x01234567 应该被拆成 低 3 字节 0x234567 + 高 1 字节 0x01
        write_tag(&mut buf, TAG_VIDEO, &[0x17, 0x00], 0x0123_4567).unwrap();
        let h = TagHeader::parse(&buf[0..11].try_into().unwrap());
        assert_eq!(h.timestamp, 0x0123_4567);
        assert_eq!(h.tag_type, TAG_VIDEO);
        assert_eq!(h.data_size, 2);
        // 尾部 PreviousTagSize
        assert_eq!(&buf[buf.len() - 4..], &13u32.to_be_bytes());
    }

    #[test]
    fn keyframe_and_headers() {
        assert!(is_video_keyframe(&[0x17, 0x01, 0x00]));
        assert!(!is_video_keyframe(&[0x27, 0x01, 0x00]));
        assert!(is_avc_sequence_header(&[0x17, 0x00, 0x00]));
        assert!(!is_avc_sequence_header(&[0x17, 0x01, 0x00]));
        assert!(is_aac_sequence_header(&[0xAF, 0x00]));
        assert!(!is_aac_sequence_header(&[0xAF, 0x01]));
    }

    /// HEVC：`0x1C 00` 是配置块，`0x1C 01` 是裸帧。
    /// 判定必须能区分这两者，否则会把每个关键帧都当成新配置块。
    #[test]
    fn hevc_sequence_header_is_recognised() {
        assert!(is_hevc_sequence_header(&[
            0x1C, 0x00, 0x00, 0x00, 0x00, 0x01
        ]));
        assert!(!is_hevc_sequence_header(&[0x1C, 0x01, 0x00, 0x00, 0x85]));
        // 非关键帧帧头（0x2C）即使 CodecID 对也不算配置块
        assert!(!is_hevc_sequence_header(&[0x2C, 0x01, 0x00]));
        // AVC 的配置块不能被误判成 HEVC
        assert!(!is_hevc_sequence_header(&[0x17, 0x00, 0x00]));

        assert!(is_video_sequence_header(&[0x17, 0x00, 0x00]), "AVC 也要认");
        assert!(is_video_sequence_header(&[0x1C, 0x00, 0x00]), "HEVC 也要认");
        assert!(
            !is_video_sequence_header(&[0x1C, 0x01, 0x00]),
            "裸帧不是配置块"
        );
    }

    /// 「原始数据」模式的底线：读出来再拼回去，必须和输入的每一个字节相同
    #[test]
    fn raw_roundtrip_is_byte_identical() {
        // 造一段带 FLV 头和 3 个 tag 的流，时间戳故意用大值，验证不会被改
        let mut src = Vec::new();
        src.extend_from_slice(b"FLV");
        src.push(1); // version
        src.push(0x05); // 有音视频
        src.extend_from_slice(&9u32.to_be_bytes());
        src.extend_from_slice(&0u32.to_be_bytes());

        let mut tag = |ty: u8, body: &[u8], ts: u32| {
            write_tag(&mut src, ty, body, ts).unwrap();
        };
        tag(TAG_SCRIPT, b"onMetaData", 0);
        tag(TAG_VIDEO, &[0x17, 0x00, 0x00, 0x00, 0x01], 149_530_632);
        tag(TAG_AUDIO, &[0xAF, 0x01, 0xAA, 0xBB], 149_530_640);

        let mut reader = FlvReader::new(&src[..]).unwrap();
        let mut rebuilt = reader.header.clone();
        loop {
            match reader.read_tag_bytes() {
                Ok((_h, _body, raw)) => rebuilt.extend_from_slice(&raw),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(rebuilt, src);
    }
}
