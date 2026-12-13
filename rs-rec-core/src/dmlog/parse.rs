//! 弹幕事件解析：把原始 JSON 拆成 [`Event`]，认不出来的返回空。
//!
//! `SEND_GIFT_V2` 的礼物内容在 `data.pb`（base64 的 protobuf），
//! 字段号对齐官方 `SendGiftV2Broadcast`，见 [`parse_gift_v2`]。

use super::*;
pub fn parse_events(json: &str) -> Vec<Event> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let cmd_raw = match v.get("cmd").and_then(|x| x.as_str()) {
        Some(c) => c,
        None => return Vec::new(),
    };
    if cmd_raw.split(':').next().unwrap_or(cmd_raw) == "SEND_GIFT_V2" {
        return parse_gift_v2(&v);
    }
    parse_event(json).into_iter().collect()
}

/// 极简 protobuf 游标：只会 varint / length-delimited / skip，够读 SEND_GIFT_V2。
struct Pb<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Pb<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, i: 0 }
    }

    fn done(&self) -> bool {
        self.i >= self.b.len()
    }

    fn varint(&mut self) -> Option<u64> {
        let mut r = 0u64;
        let mut s = 0u32;
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            r |= ((c & 0x7f) as u64) << s;
            if c & 0x80 == 0 {
                return Some(r);
            }
            s += 7;
            if s >= 64 {
                return None;
            }
        }
    }

    fn tag(&mut self) -> Option<(u64, u64)> {
        let k = self.varint()?;
        Some((k >> 3, k & 7))
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let l = self.varint()? as usize;
        let end = self.i.checked_add(l)?;
        if end > self.b.len() {
            return None;
        }
        let d = &self.b[self.i..end];
        self.i = end;
        Some(d)
    }

    fn str(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }

    fn skip(&mut self, wt: u64) -> Option<()> {
        match wt {
            0 => self.varint().map(|_| ()),
            1 => {
                self.i = self.i.checked_add(8)?;
                (self.i <= self.b.len()).then_some(())
            }
            2 => self.bytes().map(|_| ()),
            5 => {
                self.i = self.i.checked_add(4)?;
                (self.i <= self.b.len()).then_some(())
            }
            _ => None,
        }
    }
}

/// 抽 `data.pb`，按官方 `SendGiftV2Broadcast` 的字段号解：
/// 广播 #1 uid / #2 uname / #10 礼物项 / #11 switch；礼物项 #2 名称 / #3 数量。
/// `switch` 不为 true 的整条丢弃——官方 C# 与网页端都是这么做的（否则会把
/// 不该当礼物显示的广播也写进弹幕文件）。
fn parse_gift_v2(v: &serde_json::Value) -> Vec<Event> {
    use base64::Engine as _;
    let pb = v
        .get("data")
        .and_then(|d| d.get("pb"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let raw = match base64::engine::general_purpose::STANDARD.decode(pb) {
        Ok(b) => b,
        Err(_) => return Vec::new(),
    };

    let mut r = Pb::new(&raw);
    let mut uid: i64 = 0;
    let mut uname = String::new();
    let mut switch = false;
    let mut gifts: Vec<(String, i64)> = Vec::new();

    while !r.done() {
        let Some((f, wt)) = r.tag() else { break };
        match (f, wt) {
            (1, 0) => uid = r.varint().unwrap_or(0) as i64,
            (2, 2) => uname = r.str().unwrap_or_default(),
            (11, 0) => switch = r.varint().unwrap_or(0) != 0,
            (10, 2) => {
                let sub = r.bytes().unwrap_or(&[]);
                let mut g = Pb::new(sub);
                let mut name = String::new();
                let mut num: i64 = 0;
                while !g.done() {
                    let Some((gf, gwt)) = g.tag() else { break };
                    match (gf, gwt) {
                        (2, 2) => name = g.str().unwrap_or_default(),
                        (3, 0) => num = g.varint().unwrap_or(0) as i64,
                        _ => {
                            if g.skip(gwt).is_none() {
                                break;
                            }
                        }
                    }
                }
                if !name.is_empty() {
                    gifts.push((name, num));
                }
            }
            _ => {
                if r.skip(wt).is_none() {
                    break;
                }
            }
        }
    }

    if !switch {
        return Vec::new();
    }

    gifts
        .into_iter()
        .map(|(gift_name, count)| Event::Gift {
            uname: uname.clone(),
            uid,
            gift_name,
            count,
        })
        .collect()
}

/// `INTERACT_WORD_V2` / `INTERACT_WORD`：进入直播间、关注、分享这类互动提示。
///
/// 解析成普通弹幕事件，文本按 `msg_type` 给（1 进入 / 2 关注 / 3 分享 / 4 特关 / 5 互粉）。
/// 不进 `Event::Dm` 的话，它既不落盘也不参与过滤，用户配的「进来了」规则永远没命中对象。
/// 新版走 `data.pb`（protobuf：1 uid / 2 uname / 5 msg_type），老版是 `data` 里的平铺字段。
fn parse_interact(v: &serde_json::Value) -> Option<Event> {
    use base64::Engine as _;
    let d = v.get("data")?;
    let (uid, uname, ty) = match d.get("pb").and_then(|x| x.as_str()) {
        Some(pb) => {
            let raw = base64::engine::general_purpose::STANDARD.decode(pb).ok()?;
            let mut r = Pb::new(&raw);
            let mut uid: i64 = 0;
            let mut uname = String::new();
            let mut ty: u64 = 1;
            while !r.done() {
                let Some((f, wt)) = r.tag() else { break };
                match (f, wt) {
                    (1, 0) => uid = r.varint().unwrap_or(0) as i64,
                    (2, 2) => uname = r.str().unwrap_or_default(),
                    (5, 0) => ty = r.varint().unwrap_or(1),
                    _ => {
                        if r.skip(wt).is_none() {
                            break;
                        }
                    }
                }
            }
            (uid, uname, ty)
        }
        None => (
            d.get("uid").and_then(|x| x.as_i64()).unwrap_or(0),
            d.get("uname")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            d.get("msg_type").and_then(|x| x.as_u64()).unwrap_or(1),
        ),
    };
    if uname.is_empty() {
        return None;
    }
    let text = match ty {
        2 => "关注了主播",
        3 => "分享了直播间",
        4 => "特别关注了主播",
        5 => "互粉了",
        _ => "进来了",
    };
    Some(Event::Dm {
        text: text.to_string(),
        uname,
        uid,
        // 当成滚动弹幕处理：mode 1、字号 25、白色，播放器里就是一条普通飘屏
        mode: 1,
        size: 25,
        color: 0xFF_FFFF,
        st: 0,
        guard: 0,
    })
}

/// 按 `cmd` 分发。认不出来的返回 None（B 站消息类型几十种，绝大部分不需要落盘）。
/// 注意：`SEND_GIFT_V2` 一条消息可能有多件礼物，这个函数返回不了多条，
/// 写盘那条路请用 [`parse_events`]。
pub fn parse_event(json: &str) -> Option<Event> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let cmd_raw = v.get("cmd").and_then(|x| x.as_str())?;
    let cmd = cmd_raw.split(':').next().unwrap_or(cmd_raw);

    match cmd {
        "DANMU_MSG" => {
            let info = v.get("info")?.as_array()?;
            let text = info
                .get(1)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let user = info.get(2).and_then(|x| x.as_array());
            let uid = user
                .and_then(|u| u.first())
                .and_then(|x| x.as_i64())
                .unwrap_or(0);
            let uname = user
                .and_then(|u| u.get(1))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let head = info.first().and_then(|x| x.as_array());
            let mode = head
                .and_then(|h| h.get(1))
                .and_then(|x| x.as_i64())
                .unwrap_or(1);
            let size = head
                .and_then(|h| h.get(2))
                .and_then(|x| x.as_i64())
                .unwrap_or(25);
            let color = head
                .and_then(|h| h.get(3))
                .and_then(|x| x.as_i64())
                .unwrap_or(0xFF_FFFF);
            let st = head
                .and_then(|h| h.get(4))
                .and_then(|x| x.as_i64())
                .unwrap_or(0);
            let guard = info.get(7).and_then(|x| x.as_i64()).unwrap_or(0);
            Some(Event::Dm {
                text,
                uname,
                uid,
                mode,
                size,
                color,
                st,
                guard,
            })
        }
        "INTERACT_WORD_V2" => parse_interact(&v),
        "INTERACT_WORD" => parse_interact(&v),
        "SEND_GIFT" => {
            let d = v.get("data")?;
            Some(Event::Gift {
                uname: d
                    .get("uname")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                uid: d.get("uid").and_then(|x| x.as_i64()).unwrap_or(0),
                gift_name: d
                    .get("giftName")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                count: d.get("num").and_then(|x| x.as_i64()).unwrap_or(0),
            })
        }
        "SUPER_CHAT_MESSAGE" => {
            let d = v.get("data")?;
            Some(Event::Sc {
                text: d
                    .get("message")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                uname: d
                    .get("user_info")
                    .and_then(|u| u.get("uname"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                uid: d.get("uid").and_then(|x| x.as_i64()).unwrap_or(0),
                price: d.get("price").and_then(|x| x.as_f64()).unwrap_or(0.0),
                keep: d.get("time").and_then(|x| x.as_i64()).unwrap_or(0),
            })
        }
        "GUARD_BUY" => {
            let d = v.get("data")?;
            Some(Event::Guard {
                uname: d
                    .get("username")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                uid: d.get("uid").and_then(|x| x.as_i64()).unwrap_or(0),
                level: d.get("guard_level").and_then(|x| x.as_i64()).unwrap_or(0),
                count: d.get("num").and_then(|x| x.as_i64()).unwrap_or(0),
            })
        }
        _ => None,
    }
}

/// 弹幕流里的「状态机」消息。
///
/// 这些**不写进弹幕 XML**——C# 的 `BasicDanmakuWriter` 只认评论 / SC / 礼物 / 上舰
/// 四种（`BasicDanmakuWriter.cs` 第 118 行那个类型判断），LIVE / PREPARING 之类
/// 在 C# 里只用来改房间的 `Streaming` 状态和打日志。这里照做。
#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    /// `LIVE`：开播
    Start,
    /// `PREPARING`：下播/未开播
    End,
    RoomChange {
        title: Option<String>,
        parent_area: Option<String>,
        area: Option<String>,
    },
    /// `ROOM_LOCK`：直播间被封禁
    RoomLock,
    /// `CUT_OFF`：被管理员切断
    CutOff,
}

/// 解析状态机消息。不是这几类就返回 None。
pub fn parse_live_event(json: &str) -> Option<LiveEvent> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let cmd_raw = v.get("cmd").and_then(|x| x.as_str())?;
    let cmd = cmd_raw.split(':').next().unwrap_or(cmd_raw);

    let str_at = |path: &[&str]| -> Option<String> {
        let mut cur = &v;
        for k in path {
            cur = cur.get(*k)?;
        }
        cur.as_str().map(|s| s.to_string())
    };

    match cmd {
        "LIVE" => Some(LiveEvent::Start),
        "PREPARING" => Some(LiveEvent::End),
        "ROOM_CHANGE" => Some(LiveEvent::RoomChange {
            title: str_at(&["data", "title"]),
            parent_area: str_at(&["data", "parent_area_name"]),
            area: str_at(&["data", "area_name"]),
        }),
        "ROOM_LOCK" => Some(LiveEvent::RoomLock),
        "CUT_OFF" => Some(LiveEvent::CutOff),
        _ => None,
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    #[test]
    fn parses_state_machine_commands() {
        assert_eq!(
            parse_live_event(r#"{"cmd":"LIVE","roomid":123}"#),
            Some(LiveEvent::Start)
        );
        assert_eq!(
            parse_live_event(r#"{"cmd":"PREPARING","roomid":123}"#),
            Some(LiveEvent::End)
        );
        assert_eq!(
            parse_live_event(r#"{"cmd":"ROOM_LOCK","data":{}}"#),
            Some(LiveEvent::RoomLock)
        );
        assert_eq!(
            parse_live_event(r#"{"cmd":"CUT_OFF","data":{}}"#),
            Some(LiveEvent::CutOff)
        );

        match parse_live_event(
            r#"{"cmd":"ROOM_CHANGE","data":{"title":"新标题","area_name":"手游","parent_area_name":"手游"}}"#,
        ) {
            Some(LiveEvent::RoomChange {
                title,
                area,
                parent_area,
            }) => {
                assert_eq!(title.as_deref(), Some("新标题"));
                assert_eq!(area.as_deref(), Some("手游"));
                assert_eq!(parent_area.as_deref(), Some("手游"));
            }
            o => panic!("解析成了 {o:?}"),
        }

        // 普通弹幕不能误判成状态事件
        assert!(parse_live_event(r#"{"cmd":"DANMU_MSG","info":[]}"#).is_none());
    }

    /// 这五个 cmd 绝不能进弹幕 XML——C# 的 BasicDanmakuWriter 只认评论/SC/礼物/上舰
    #[test]
    fn state_events_never_become_xml_events() {
        for cmd in ["LIVE", "PREPARING", "ROOM_CHANGE", "ROOM_LOCK", "CUT_OFF"] {
            let json = format!(r#"{{"cmd":"{cmd}","data":{{}}}}"#);
            assert!(parse_event(&json).is_none(), "{cmd} 不该被当成可写事件");
        }
    }

    fn put_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }

    /// INTERACT_WORD_V2 的 pb 按 1 uid / 2 uname / 5 msg_type 解，文本随类型变
    #[test]
    fn parses_interact_word_v2_pb() {
        use base64::Engine as _;
        for (ty, want) in [(1u64, "进来了"), (2, "关注了主播"), (5, "互粉了")] {
            let mut raw = vec![0x08];
            put_varint(&mut raw, 91412430);
            raw.push(0x12);
            put_varint(&mut raw, "阿甲".len() as u64);
            raw.extend_from_slice("阿甲".as_bytes());
            raw.push(0x28);
            put_varint(&mut raw, ty);
            let pb = base64::engine::general_purpose::STANDARD.encode(&raw);
            let json =
                format!(r#"{{"cmd":"INTERACT_WORD_V2","data":{{"dmscore":10,"pb":"{pb}"}}}}"#);
            match parse_event(&json) {
                Some(Event::Dm {
                    text, uname, uid, ..
                }) => {
                    assert_eq!(text, want, "msg_type {ty} 的文本不对");
                    assert_eq!(uname, "阿甲");
                    assert_eq!(uid, 91412430);
                }
                o => panic!("msg_type {ty} 解析成了 {o:?}"),
            }
        }
        // 老版 JSON 平铺字段也要认
        let old = r#"{"cmd":"INTERACT_WORD","data":{"uid":1,"uname":"乙","msg_type":1}}"#;
        assert!(matches!(parse_event(old), Some(Event::Dm { ref text, .. }) if text == "进来了"));
    }
}
