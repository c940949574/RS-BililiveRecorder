//! 播放器弹幕层：从录制目录里跟视频同名的 `.xml` 增量读，按播放进度对齐。
//!
//! 核心边录边写这个 XML，里面已经是 `recordDanmakuFilter` 过滤之后的内容，
//! 所以这里不需要再过滤一遍——显示出来的天然就是“保留下来的那些”。
//!
//! 只做三件事：增量读、解析 `<d p="...">`、按时间窗取。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::Color32;

/// 一条弹幕。`t` 是相对本文件开头的秒数，和播放器的 `played` 同一标尺。
#[derive(Clone, Debug)]
pub struct DmItem {
    pub t: f64,
    pub text: String,
    pub color: Color32,
    /// 1=滚动 4=底部 5=顶部（B站 p 属性的第 2 位）
    pub mode: i64,
}

pub struct DmTrack {
    path: Option<PathBuf>,
    /// 已经读到第几个字节
    offset: u64,
    /// 上次没读完的半行。按字节留，避免把多字节的中文从中间切坏
    tail: Vec<u8>,
    items: Vec<DmItem>,
    last_pump: Instant,
}

impl Default for DmTrack {
    fn default() -> Self {
        Self::new()
    }
}

impl DmTrack {
    pub fn new() -> Self {
        Self {
            path: None,
            offset: 0,
            tail: Vec::new(),
            items: Vec::new(),
            // 往前挪一秒，让第一次 pump 立刻生效
            last_pump: Instant::now() - Duration::from_secs(1),
        }
    }

    #[allow(dead_code)] // 只在测试里数条数
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// 立刻读一次，不等 500ms 节流。切片时用，免得新片头半秒没弹幕。
    pub fn pump_now(&mut self) {
        self.last_pump = Instant::now() - Duration::from_secs(1);
        self.pump();
    }

    /// 换片：视频换了就清空重读。同一个文件重复调用不做任何事。
    pub fn sync(&mut self, video: &Path) {
        let xml = video.with_extension("xml");
        if self.path.as_deref() == Some(xml.as_path()) {
            return;
        }
        self.path = Some(xml);
        self.offset = 0;
        self.tail.clear();
        self.items.clear();
        self.pump_now();
    }

    /// 增量读。500ms 一次够了：核心那边是按条数/间隔攒批 flush 的，
    /// 查太勤既看不到更多内容，还白白多几次 open + seek。
    pub fn pump(&mut self) {
        if self.last_pump.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.last_pump = Instant::now();

        let Some(p) = self.path.clone() else { return };
        let Ok(mut f) = File::open(&p) else { return };
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() || buf.is_empty() {
            return;
        }
        self.offset += buf.len() as u64;
        self.tail.extend_from_slice(&buf);

        let mut start = 0usize;
        for i in 0..self.tail.len() {
            if self.tail[i] == b'\n' {
                if let Some(it) = parse_line(&self.tail[start..i]) {
                    self.items.push(it);
                }
                start = i + 1;
            }
        }
        if start > 0 {
            self.tail.drain(..start);
        }
    }

    /// 时间窗内的弹幕。`items` 是按写盘顺序递增的，二分就够，不用线性扫。
    pub fn window(&self, from: f64, to: f64) -> &[DmItem] {
        let a = self.items.partition_point(|it| it.t < from);
        let b = self.items.partition_point(|it| it.t <= to);
        &self.items[a..b]
    }
}

/// 解析一行 `<d p="ts,mode,size,color,..." user="...">文本</d>`。
/// 不是弹幕行（注释、根元素、SC/礼物标签）一律返回 None。
fn parse_line(line: &[u8]) -> Option<DmItem> {
    let s = std::str::from_utf8(line).ok()?.trim();
    let rest = &s[s.find("<d p=\"")? + 6..];
    let q = rest.find('"')?;
    let p = &rest[..q];
    let after = &rest[q + 1..];
    let gt = after.find('>')?;
    let body = &after[gt + 1..];
    let end = body.find("</d>")?;

    let mut f = p.split(',');
    let t: f64 = f.next()?.parse().ok()?;
    let mode = f.next().and_then(|x| x.trim().parse().ok()).unwrap_or(1);
    let _size = f.next();
    let rgb = f
        .next()
        .and_then(|x| x.trim().parse::<u32>().ok())
        .unwrap_or(0xFF_FFFF);

    Some(DmItem {
        t,
        text: unescape(&body[..end]),
        color: Color32::from_rgb(
            ((rgb >> 16) & 0xFF) as u8,
            ((rgb >> 8) & 0xFF) as u8,
            (rgb & 0xFF) as u8,
        ),
        mode,
    })
}

/// XML 里只有这几种实体，`&amp;` 放最后换，否则 `&amp;lt;` 会被二次解码
fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_time_mode_and_color() {
        let line =
            r#"  <d p="12.345,1,25,16711680,1700000000000,0,abc,0" user="甲">你好 &amp; hi</d>"#;
        let it = parse_line(line.as_bytes()).unwrap();
        assert!((it.t - 12.345).abs() < 1e-9);
        assert_eq!(it.mode, 1);
        assert_eq!(it.text, "你好 & hi");
        assert_eq!(it.color, Color32::from_rgb(0xFF, 0x00, 0x00));
    }

    #[test]
    fn ignores_non_danmaku_lines() {
        assert!(parse_line(br#"<?xml version="1.0" encoding="utf-8"?>"#).is_none());
        assert!(parse_line(br#"<gift ts="1.0" user="a" />"#).is_none());
        assert!(parse_line(b"</i>").is_none());
    }

    /// 半行要留到下一次；而且切在多字节字符中间时不能把中文弄坏
    #[test]
    fn keeps_partial_line_and_channels_utf8() {
        let dir = std::env::temp_dir().join(format!("rs_dm_overlay_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("a.flv");
        std::fs::write(&video, b"x").unwrap();
        let xml = dir.join("a.xml");

        let head = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<i>\n";
        let line1 = "  <d p=\"1.000,1,25,16777215,0,0,u,0\" user=\"甲\">第一条</d>\n";
        let line2_prefix = "  <d p=\"2.000,1,25,16777215,0,0,u,0\" user=\"乙\">第";
        let line2 = "  <d p=\"2.000,1,25,16777215,0,0,u,0\" user=\"乙\">第二条</d>\n";

        let mut t = DmTrack::new();
        t.sync(&video);

        std::fs::write(&xml, head).unwrap();
        t.last_pump = Instant::now() - Duration::from_secs(1);
        t.pump();
        assert_eq!(t.len(), 0);

        // 第一条整行 + 第二条只给到「第」字的第一个字节（UTF-8 三字节里的 1/3）
        let partial = format!("{head}{line1}{line2_prefix}");
        let cut = partial.len() - "第".len() + 1;
        std::fs::write(&xml, &partial.as_bytes()[..cut]).unwrap();
        t.last_pump = Instant::now() - Duration::from_secs(1);
        t.pump();
        assert_eq!(t.len(), 1, "只有第一条整行能出来");
        assert_eq!(t.window(0.0, 5.0)[0].text, "第一条");

        // 把剩下的补上
        std::fs::write(&xml, format!("{head}{line1}{line2}")).unwrap();
        t.last_pump = Instant::now() - Duration::from_secs(1);
        t.pump();
        assert_eq!(t.len(), 2, "补全后第二条也要出来");
        assert_eq!(t.window(1.5, 2.5)[0].text, "第二条");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_is_half_open_and_empty_outside() {
        let dir = std::env::temp_dir().join(format!("rs_dm_win_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("b.flv");
        std::fs::write(&video, b"x").unwrap();
        let xml = dir.join("b.xml");
        std::fs::write(
            &xml,
            "<i>\n  <d p=\"1.0,1,25,16777215,0,0,u,0\" user=\"a\">A</d>\n  <d p=\"3.0,1,25,16777215,0,0,u,0\" user=\"b\">B</d>\n</i>\n",
        )
        .unwrap();

        let mut t = DmTrack::new();
        t.sync(&video);
        t.last_pump = Instant::now() - Duration::from_secs(1);
        t.pump();

        assert_eq!(t.len(), 2);
        assert_eq!(t.window(0.0, 2.0).len(), 1);
        assert_eq!(t.window(2.0, 4.0).len(), 1);
        assert_eq!(t.window(10.0, 20.0).len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
