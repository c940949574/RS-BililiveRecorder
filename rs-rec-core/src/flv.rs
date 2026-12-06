//! 极简 FLV 解析。
//!
//! 只做录制分段必需的那点事：按 tag 边界读、认关键帧、认序列头。
//! 不解释 tag 内部语义，不做时间戳修复——时间戳原样搬运，只做整体平移。

use std::io::{self, Read};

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
pub fn write_tag(
    out: &mut impl io::Write,
    tag_type: u8,
    body: &[u8],
    ts: u32,
) -> io::Result<()> {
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

/// AAC 序列头：SoundFormat==10 且 AACPacketType==0
pub fn is_aac_sequence_header(body: &[u8]) -> bool {
    body.len() >= 2 && (body[0] >> 4) == 10 && body[1] == 0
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
}
