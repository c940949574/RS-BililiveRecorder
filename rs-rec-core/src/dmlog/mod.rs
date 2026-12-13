//! 弹幕 XML 写入（模块入口）。
//!
//! 输出格式与 C# 版 `BasicDanmakuWriter` 逐项对齐：同一个根元素 `<i>`、
//! 同一套子元素（`d` / `sc` / `gift` / `guard`）、同样的属性名与顺序，
//! 连内嵌的 XSL 样式都原样搬过来（`dmlog_style.xsl`，浏览器直接打开可读）。
//!
//! 为什么必须对齐：这文件后续会被 BililiveRecorder 的工具箱（弹幕合并、
//! 弹幕时间轴对齐）和一堆第三方播放器读取，格式差一点就解析不出来。
//!
//! - [`parse`]：JSON → 事件（含 `SEND_GIFT_V2` 的 protobuf）
//! - [`write`]：事件 → XML，以及弹幕录制会话

mod parse;
mod write;

pub use parse::*;
pub use write::*;

/// 内嵌样式，从 C# 源码 `BasicDanmakuWriter.cs` 原样提取。
const STYLE: &str = include_str!("dmlog_style.xsl");

#[derive(Debug, Clone, Default)]
pub struct RoomMeta {
    pub room_id: i64,
    pub short_id: i64,
    pub name: String,
    pub title: String,
    pub area_parent: String,
    pub area_child: String,
    pub version: String,
}

/// XML 里不能出现的字符（C# 版用正则过滤的那些）。
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // 控制字符与 BOM 之类会让 XML 解析器直接报错
            c if (c as u32) < 0x20 && c != '\n' && c != '\r' && c != '\t' => {}
            '\u{7f}'..='\u{9f}' => {}
            '\u{feff}' | '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

fn attr(s: &str) -> String {
    esc(s)
}

/// 当前 Unix 秒
pub(crate) fn now_unix() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 简易本地时间格式化成 C# `"O"` 的样子：2026-12-07T02:30:00.0000000+08:00
pub(crate) fn iso_now() -> String {
    iso_from_unix(now_unix())
}

/// 指定 Unix 秒 → 东八区 ISO 串
pub(crate) fn iso_from_unix(secs: i64) -> String {
    // 固定东八区：目标用户与 B 站都在这，没有夏令时
    let local = secs + 8 * 3600;
    let days = local.div_euclid(86400);
    let tod = local.rem_euclid(86400);
    let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.0000000+08:00")
}

/// 1970-01-01 起的天数 → (年, 月, 日)，Howard Hinnant 的算法
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 解析出来的一条可写事件。
#[derive(Debug, Clone)]
pub enum Event {
    Dm {
        text: String,
        uname: String,
        uid: i64,
        mode: i64,
        size: i64,
        color: i64,
        st: i64,
        guard: i64,
    },
    Sc {
        text: String,
        uname: String,
        uid: i64,
        price: f64,
        keep: i64,
    },
    Gift {
        uname: String,
        uid: i64,
        gift_name: String,
        count: i64,
    },
    Guard {
        uname: String,
        uid: i64,
        level: i64,
        count: i64,
    },
}

/// 取原始 JSON 里该放进 `raw` 属性的那段。
/// 弹幕放 `info` 数组，SC / 礼物 / 上舰放 `data` 对象——和官方 BasicDanmakuWriter 的分法一致。
fn raw_payload(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let part = v.get("info").or_else(|| v.get("data"))?;
    serde_json::to_string(part).ok()
}

/// 一条 JSON 可能拆出多条事件：`SEND_GIFT_V2` 的 protobuf 里允许一次带多件礼物
/// （盲盒批量结果就是这种），官方 C# 也是每件写一个 `<gift>` 元素。

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml_specials() {
        assert_eq!(esc("a<b>c&d\"e'f"), "a&lt;b&gt;c&amp;d&quot;e&apos;f");
        assert_eq!(esc("正常弹幕"), "正常弹幕");
        assert_eq!(esc("含\u{0}控制\u{7}符"), "含控制符");
    }

    #[test]
    fn parses_danmu_msg() {
        let json = r#"{"cmd":"DANMU_MSG:4:0:2:2:2:0","info":[[1,1,25,16777215,1796582928947,0,0,"",0],"\u5f39\u5e55\u5185\u5bb9",[123456,"\u7528\u6237"],0,0,null,0,3]}"#;
        match parse_event(json).unwrap() {
            Event::Dm {
                text,
                uname,
                uid,
                mode,
                size,
                color,
                st,
                guard,
            } => {
                assert_eq!(text, "弹幕内容");
                assert_eq!(uname, "用户");
                assert_eq!(uid, 123456);
                assert_eq!(mode, 1);
                assert_eq!(size, 25);
                assert_eq!(color, 16777215);
                assert_eq!(st, 1796582928947);
                assert_eq!(guard, 3);
            }
            other => panic!("解析成了 {other:?}"),
        }
    }

    #[test]
    fn parses_gift_and_sc() {
        let gift = r#"{"cmd":"SEND_GIFT","data":{"giftName":"辣条","uname":"A","uid":7,"num":3}}"#;
        match parse_event(gift).unwrap() {
            Event::Gift {
                gift_name,
                count,
                uid,
                ..
            } => {
                assert_eq!(gift_name, "辣条");
                assert_eq!(count, 3);
                assert_eq!(uid, 7);
            }
            o => panic!("{o:?}"),
        }
        let sc = r#"{"cmd":"SUPER_CHAT_MESSAGE","data":{"message":"加油","uid":9,"price":30,"time":60,"user_info":{"uname":"B"}}}"#;
        match parse_event(sc).unwrap() {
            Event::Sc {
                text,
                uname,
                price,
                keep,
                ..
            } => {
                assert_eq!(text, "加油");
                assert_eq!(uname, "B");
                assert_eq!(price, 30.0);
                assert_eq!(keep, 60);
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn ignores_unknown_cmd() {
        assert!(parse_event(r#"{"cmd":"ONLINE_RANK_COUNT","data":{}}"#).is_none());
        assert!(parse_event("not json").is_none());
    }

    #[test]
    fn writes_valid_xml_file() {
        let dir = std::env::temp_dir().join("rs_dm_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("t.xml");
        let meta = RoomMeta {
            room_id: 1743783069,
            short_id: 0,
            name: "鱼吃鲨鲨".into(),
            title: "标题&测试".into(),
            area_parent: "娱乐".into(),
            area_child: "聊天".into(),
            version: "1.0.0".into(),
        };
        let mut w = DmWriter::create(&path, &meta, WriteOpts::default()).unwrap();
        assert!(w.on_json(r#"{"cmd":"DANMU_MSG","info":[[1,1,25,16777215,1796582928947,0,0,"",0],"hi",[1,"u"],0,0,null,0,0]}"#));
        assert!(!w.on_json(r#"{"cmd":"ONLINE_RANK_COUNT","data":{}}"#));
        w.finish();
        let s = std::fs::read_to_string(&path).unwrap();
        assert!(s.starts_with("<?xml version=\"1.0\""));
        assert!(s.contains("<i>"));
        assert!(s.contains("</i>"));
        assert!(s.contains("title=\"标题&amp;测试\""));
        assert!(s.contains("<d p=\"0.0"), "时间戳应从小数开始");
        assert_eq!(w.count_dm, 1);
    }

    #[test]
    fn civil_from_days_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2026-12-07 = 1970 起第 20794 天
        assert_eq!(civil_from_days(20794), (2026, 12, 7));
    }

    #[test]
    fn parses_send_gift_v2_protobuf() {
        // 真实样本（德云色 545068，2026-12-07）：一条「粉丝团灯牌」
        let pb = "CIGR5hQSEOaxn+WMly3oirHlt7LlvIAaSmh0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9mYWNlL2ExMTBkNDY3YjdhMjE3MjE3NzgxMjNlMWY0NDFhMDc0ZTAzZGJjOWEuanBnQiUIlbWVBCgaMgnlvrfkupHoibI4zKoYQMyqGEjxkaIDUMyqGFgBUv0FCLzzARIP57KJ5Lid5Zui54Gv54mMGAEgAShkMGQ4ZEIEZ29sZEoTNDg0NzIzNjI2NjUxMDcyOTcyOFC+29jYBlgBYjpiYXRjaDpnaWZ0OmNvbWJvX2lkOjQzNjE2Mzg1Ojg3Mzk0Nzc6MzExNjQ6MTc5NjYxNTYxNC4yODEzaApwZHgFhQEAAIA/iAEBkgEG5oqV5ZaCwAHL0buwAeoBHAoV6ICB5a6e5oao5Y6a55qE56yR56yREJW1lQSKArMCCJW1lQQSqwIKFeiAgeWunuaGqOWOmueahOeskeeskRJKaHR0cHM6Ly9pMC5oZHNsYi5jb20vYmZzL2ZhY2UvNTlkYTMyOWE1MzZiMTQ4YjBlOGQxOTE0M2I2ODZkMmRhMDZkYWQ5My5qcGcyYwoV6ICB5a6e5oao5Y6a55qE56yR56yREkpodHRwczovL2kwLmhkc2xiLmNvbS9iZnMvZmFjZS81OWRhMzI5YTUzNmIxNDhiMGU4ZDE5MTQzYjY4NmQyZGEwNmRhZDkzLmpwZzphCAISXWJpbGliaWxpIDIwMjLnmb7lpKdVUOS4u+OAgTIwMjLnm7Tmkq3lubTluqblvLnluZXkurrmsJTlpZZVUOS4u+OAgeiBjOS4mua4uOaIj+ino+ivtOWtmeS6mum+mZICBwiM4NcCEAGaAuUBCkpodHRwczovL3MxLmhkc2xiLmNvbS9iZnMvbGl2ZS9lMDUxZGZkNDU1NzY3OGY4ZWRjYWM0OTkzZWQwMGEwOTM1Y2JkOWNjLnBuZxJLaHR0cHM6Ly9pMC5oZHNsYi5jb20vYmZzL2xpdmUvMzJiNzk5MTIwZTE2MTRmYTYyNzViNmQxNWRhN2E1MmIyMWRkMDE5ZC53ZWJwKkpodHRwczovL2kwLmhkc2xiLmNvbS9iZnMvbGl2ZS84MTZmOGI3YWEyMTMyODg4ZmNlOTI4Y2RmYjE3YjljZjIxY2MwODIzLmdpZqoCFAgBEgcI9bfwAhACEgcIjODXAhABWAFqAggGerYCCIGR5hQSywEKEOaxn+WMly3oirHlt7LlvIASSmh0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9mYWNlL2ExMTBkNDY3YjdhMjE3MjE3NzgxMjNlMWY0NDFhMDc0ZTAzZGJjOWEuanBnMl4KEOaxn+WMly3oirHlt7LlvIASSmh0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9mYWNlL2ExMTBkNDY3YjdhMjE3MjE3NzgxMjNlMWY0NDFhMDc0ZTAzZGJjOWEuanBnOgsg////////////ARphCgnlvrfkupHoibIQGhjMqhgg8ZGiAyjMqhgwzKoYSAFQlbWVBGCuSXoJIzNGQjRGNjk5ggEJIzNGQjRGNjk5igEJIzNGQjRGNjk5kgEHI0ZGRkZGRpoBCSMzRkI0RjZFNg==";
        let json = format!(
            r#"{{"cmd":"SEND_GIFT_V2","danmu":{{"area":1}},"data":{{"dmscore":140,"pb":"{pb}"}}}}"#
        );
        let evs = parse_events(&json);
        assert_eq!(evs.len(), 1, "应拆出一条礼物");
        match &evs[0] {
            Event::Gift {
                uname,
                uid,
                gift_name,
                count,
            } => {
                assert_eq!(uname, "江北-花已开");
                assert_eq!(*uid, 43_616_385);
                assert_eq!(gift_name, "粉丝团灯牌");
                assert_eq!(*count, 1);
            }
            _ => panic!("应为礼物事件"),
        }

        // 没有 pb 的 V2、坏 base64 都不能炸
        assert!(parse_events(r#"{"cmd":"SEND_GIFT_V2","data":{"dmscore":476}}"#).is_empty());
        assert!(parse_events(r#"{"cmd":"SEND_GIFT_V2","data":{"pb":"not base64!"}}"#).is_empty());
    }

    /// 用最小 protobuf 拼一条 SEND_GIFT_V2。真实样本只覆盖得到「单礼物 + switch=1」，
    /// 「一条多礼物」和「switch=0」这两种只能自己拼。
    fn synth_gift_v2(switch: u64, gifts: &[(&str, u64)]) -> String {
        fn varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let b = (v & 0x7f) as u8;
                v >>= 7;
                if v == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn field_bytes(f: u64, body: &[u8], out: &mut Vec<u8>) {
            varint(f << 3 | 2, out);
            varint(body.len() as u64, out);
            out.extend_from_slice(body);
        }

        let mut b = Vec::new();
        varint(1 << 3, &mut b); // #1 uid
        varint(42, &mut b);
        field_bytes(2, "甲".as_bytes(), &mut b); // #2 uname
        for (name, count) in gifts {
            let mut g = Vec::new();
            field_bytes(2, name.as_bytes(), &mut g); // #2 礼物名
            varint(3 << 3, &mut g); // #3 数量
            varint(*count, &mut g);
            field_bytes(10, &g, &mut b); // #10 礼物项
        }
        varint(11 << 3, &mut b); // #11 switch
        varint(switch, &mut b);

        use base64::Engine as _;
        let pb = base64::engine::general_purpose::STANDARD.encode(&b);
        format!(r#"{{"cmd":"SEND_GIFT_V2","data":{{"pb":"{pb}"}}}}"#)
    }

    #[test]
    fn gift_v2_splits_multiple_gifts_and_respects_switch() {
        let evs = parse_events(&synth_gift_v2(1, &[("辣条", 2), ("小花花", 5)]));
        assert_eq!(evs.len(), 2, "一条消息两件礼物应拆成两条");
        let names: Vec<&str> = evs
            .iter()
            .map(|e| match e {
                Event::Gift { gift_name, .. } => gift_name.as_str(),
                _ => panic!("应全是礼物事件"),
            })
            .collect();
        assert_eq!(names, vec!["辣条", "小花花"]);
        match &evs[1] {
            Event::Gift {
                uname, uid, count, ..
            } => {
                assert_eq!(uname, "甲");
                assert_eq!(*uid, 42);
                assert_eq!(*count, 5);
            }
            _ => unreachable!(),
        }

        // switch=false：官方 C# 与网页端都按普通消息丢弃，不写礼物
        assert!(parse_events(&synth_gift_v2(0, &[("辣条", 1)])).is_empty());
    }

    #[test]
    fn one_v2_message_writes_two_gift_lines() {
        let dir = std::env::temp_dir().join(format!("rsdm_v2_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("g.xml");
        let mut o = WriteOpts::default();
        o.gift = true;
        let mut w = DmWriter::create(&p, &RoomMeta::default(), o).unwrap();
        assert!(w.on_json(&synth_gift_v2(1, &[("辣条", 2), ("小花花", 5)])));
        w.finish();
        let s = std::fs::read_to_string(&p).unwrap();
        assert_eq!(s.matches("<gift").count(), 2, "两件礼物要写两行: {s}");
        assert_eq!(w.count_gift, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod raw_attr_tests {
    use super::*;

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rsdm_{}_{}", tag, std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("t.xml")
    }

    #[test]
    fn raw_payload_takes_info_for_danmaku_and_data_for_gift() {
        let dm = r#"{"cmd":"DANMU_MSG","info":[[0,1],"hi",[123,"A"]],"other":1}"#;
        let got = raw_payload(dm).unwrap();
        assert!(got.starts_with('['), "弹幕应取 info 数组: {got}");
        assert!(got.contains("123"));

        let gift = r#"{"cmd":"SEND_GIFT","data":{"uid":7,"giftName":"辣条"}}"#;
        let got = raw_payload(gift).unwrap();
        assert!(got.starts_with('{'), "礼物应取 data 对象: {got}");
        assert!(got.contains("辣条"));
    }

    #[test]
    fn raw_off_produces_no_attribute() {
        let p = tmp_path("off");
        let mut o = WriteOpts::default();
        o.raw = false;
        let mut w = DmWriter::create(&p, &RoomMeta::default(), o).unwrap();
        w.on_json(r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1,0,0,"x",0,0],"?",[9,"甲"]]}"#);
        w.finish();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("raw="), "开关关着不该出现 raw 属性");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn raw_on_embeds_original_json_escaped() {
        let p = tmp_path("on");
        let mut o = WriteOpts::default();
        o.raw = true;
        let mut w = DmWriter::create(&p, &RoomMeta::default(), o).unwrap();
        // 带双引号的内容，验证属性内的引号被转义
        w.on_json(
            r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1,0,0,"x",0,0],"说\"你好\"",[9,"甲"]]}"#,
        );
        w.finish();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains(" raw=\""), "应有 raw 属性: {text}");
        assert!(
            !text.contains(r#"raw="{"#),
            "属性里的引号必须转义，否则 XML 断掉"
        );
        assert!(text.contains("&quot;"), "引号应转成 &quot;");
        let _ = std::fs::remove_file(&p);
    }
}
