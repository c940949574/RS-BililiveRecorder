//! 全局设置的字段清单，以及录制核心那套「可选值（hasValue / value）」的读写。
//!
//! 核心的配置接口里，每个字段都是 `{ "hasValue": bool, "value": any }`：
//! - hasValue = false：没有覆盖，使用 `/api/config/default` 里的默认值
//! - hasValue = true ：使用 value
//! 界面上每个字段配一个「覆盖默认」勾选框，对应这个语义。

use serde_json::{Map, Value, json};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Bool,
    UInt {
        min: u32,
        max: u32,
        step: u32,
        unit: &'static str,
    },
    Text,
    Multiline,
    Enum(&'static [(&'static str, i64)]),
}

pub struct Field {
    /// 请求体里的键名，如 optionalRecordMode
    pub key: &'static str,
    /// 默认配置里的键名，如 recordMode
    pub default_key: &'static str,
    pub group: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub hint: &'static str,
}

#[allow(dead_code)] // 分组顺序的单一来源，方便以后 UI 按它排
pub const GROUP_ORDER: &[&str] = &[
    "录制",
    "弹幕",
    "文件与命名",
    "通知与集成",
    "网络",
    "时序（高级）",
    "脚本（高级）",
];

const RECORD_MODE: &[(&str, i64)] = &[("标准模式", 0), ("原始数据", 1)];
const CUTTING_MODE: &[(&str, i64)] = &[("不分段", 0), ("按时间", 1), ("按大小", 2)];
const DANMAKU_TRANSPORT: &[(&str, i64)] = &[("随机", 0), ("TCP", 1), ("WS", 2), ("WSS", 3)];
const ADDRESS_FAMILY: &[(&str, i64)] = &[
    ("系统（不随机选 IP）", -1),
    ("IPv4 + IPv6", 0),
    ("仅 IPv4", 1),
    ("仅 IPv6", 2),
];

pub const FIELDS: &[Field] = &[
    // ---------- 录制 ----------
    Field {
        key: "optionalRecordMode",
        default_key: "recordMode",
        group: "录制",
        label: "录制模式",
        kind: Kind::Enum(RECORD_MODE),
        hint: "标准模式会修时间戳、跳变；原始数据模式把收到的 tag 一个字节不改地写盘，时间戳保留直播原值",
    },
    Field {
        key: "optionalCuttingMode",
        default_key: "cuttingMode",
        group: "录制",
        label: "分段方式",
        kind: Kind::Enum(CUTTING_MODE),
        hint: "录制中自动切分成多个文件",
    },
    Field {
        key: "optionalCuttingNumber",
        default_key: "cuttingNumber",
        group: "录制",
        label: "分段阈值",
        kind: Kind::UInt {
            min: 1,
            max: 100_000,
            step: 1,
            unit: "",
        },
        hint: "按时间分段时单位是分钟，按大小分段时单位是 MB",
    },
    Field {
        key: "optionalCuttingByTitle",
        default_key: "cuttingByTitle",
        group: "录制",
        label: "标题变化时也分段",
        kind: Kind::Bool,
        hint: "直播标题改变时结束当前文件、另起一个",
    },
    Field {
        key: "optionalSaveStreamCover",
        default_key: "saveStreamCover",
        group: "录制",
        label: "同时保存直播封面",
        kind: Kind::Bool,
        hint: "把封面保存成图片，放在录像文件旁边",
    },
    Field {
        key: "optionalRecordingQuality",
        default_key: "recordingQuality",
        group: "录制",
        label: "录制画质 ID",
        kind: Kind::Text,
        hint: "逗号分割，如 avc10000,hevc10000；写 av110000 会走 HLS 录 AV1（av1 只有 HLS 档）",
    },
    Field {
        key: "optionalFlvProcessorSplitOnScriptTag",
        default_key: "flvProcessorSplitOnScriptTag",
        group: "录制",
        label: "检测到缺数据时分段",
        kind: Kind::Bool,
        hint: "流里出现缺数据的迹象时切一个新文件，避免花屏蔓延",
    },
    Field {
        key: "optionalFlvProcessorDisableSplitOnH264AnnexB",
        default_key: "flvProcessorDisableSplitOnH264AnnexB",
        group: "录制",
        label: "使用实验性花屏修复判定",
        kind: Kind::Bool,
        hint: "换一种判定逻辑，个别直播效果更好，也可能更差",
    },
    Field {
        key: "optionalFlvWriteMetadata",
        default_key: "flvWriteMetadata",
        group: "录制",
        label: "写入直播信息 metadata",
        kind: Kind::Bool,
        hint: "把标题、主播、房间号写进 FLV 的 metadata，播放器能显示",
    },
    Field {
        key: "optionalTitleFilterPatterns",
        default_key: "titleFilterPatterns",
        group: "录制",
        label: "跳过录制的标题正则",
        kind: Kind::Multiline,
        hint: "每行一个正则，直播标题匹配到就不录（例如 ^(轮播|休息)）",
    },
    // ---------- 弹幕 ----------
    Field {
        key: "optionalRecordDanmaku",
        default_key: "recordDanmaku",
        group: "弹幕",
        label: "录制弹幕",
        kind: Kind::Bool,
        hint: "开关总闸，关闭后下面的弹幕选项都不生效",
    },
    Field {
        key: "optionalRecordDanmakuRaw",
        default_key: "recordDanmakuRaw",
        group: "弹幕",
        label: "保存原始弹幕",
        kind: Kind::Bool,
        hint: "额外保存未过滤的原始弹幕数据",
    },
    Field {
        key: "optionalRecordDanmakuSuperChat",
        default_key: "recordDanmakuSuperChat",
        group: "弹幕",
        label: "包含醒目留言",
        kind: Kind::Bool,
        hint: "",
    },
    Field {
        key: "optionalRecordDanmakuGift",
        default_key: "recordDanmakuGift",
        group: "弹幕",
        label: "包含礼物",
        kind: Kind::Bool,
        hint: "",
    },
    Field {
        key: "optionalRecordDanmakuGuard",
        default_key: "recordDanmakuGuard",
        group: "弹幕",
        label: "包含舰长",
        kind: Kind::Bool,
        hint: "",
    },
    Field {
        key: "optionalRecordDanmakuFilter",
        default_key: "recordDanmakuFilter",
        group: "弹幕",
        label: "过滤弹幕正则",
        kind: Kind::Multiline,
        hint: "每行一个正则，命中的不写进弹幕文件，另存为同名的 .dropped.jsonl。匹配串是“昵称 空格 文本”，写「鲨鲨泥 .*进来了」这种就行；# 开头是注释。改动在下一个录制分段生效",
    },
    Field {
        key: "optionalRecordDanmakuFlushInterval",
        default_key: "recordDanmakuFlushInterval",
        group: "弹幕",
        label: "弹幕写盘间隔",
        kind: Kind::UInt {
            min: 0,
            max: 600,
            step: 1,
            unit: "秒",
        },
        hint: "0 表示由核心自己决定",
    },
    Field {
        key: "optionalDanmakuTransport",
        default_key: "danmakuTransport",
        group: "弹幕",
        label: "弹幕服务器协议",
        kind: Kind::Enum(DANMAKU_TRANSPORT),
        hint: "连不上弹幕时可以试试换一种",
    },
    Field {
        key: "optionalDanmakuAuthenticateWithStreamerUid",
        default_key: "danmakuAuthenticateWithStreamerUid",
        group: "弹幕",
        label: "用主播 UID 认证",
        kind: Kind::Bool,
        hint: "",
    },
    // ---------- 文件与命名 ----------
    Field {
        key: "optionalFileNameRecordTemplate",
        default_key: "fileNameRecordTemplate",
        group: "文件与命名",
        label: "文件名模板",
        kind: Kind::Multiline,
        hint: "支持 {{ roomId }}、{{ name }}、{{ title }}、{{ year }}…{{ second }}、{{ \"now\" | format_date: \"yyyyMMdd-HHmmss\" }}，用 / 分目录。留空则用「主播名_时间_标题」",
    },
    // ---------- 通知与集成 ----------
    Field {
        key: "optionalWebHookUrls",
        default_key: "webHookUrls",
        group: "通知与集成",
        label: "Webhook v1",
        kind: Kind::Multiline,
        hint: "每行一个地址，开播/录完时 POST 通知",
    },
    Field {
        key: "optionalWebHookUrlsV2",
        default_key: "webHookUrlsV2",
        group: "通知与集成",
        label: "Webhook v2",
        kind: Kind::Multiline,
        hint: "新格式的 webhook，内容更全",
    },
    // ---------- 网络 ----------
    Field {
        key: "optionalNetworkTransportUseSystemProxy",
        default_key: "networkTransportUseSystemProxy",
        group: "网络",
        label: "使用系统代理",
        kind: Kind::Bool,
        hint: "",
    },
    Field {
        key: "optionalNetworkTransportAllowedAddressFamily",
        default_key: "networkTransportAllowedAddressFamily",
        group: "网络",
        label: "允许的 IP 协议",
        kind: Kind::Enum(ADDRESS_FAMILY),
        hint: "核心默认会在 IPv4/IPv6 之间随机选，遇到网络问题时可以固定",
    },
    Field {
        key: "optionalNetworkTransportBindAddress",
        default_key: "networkTransportBindAddress",
        group: "网络",
        label: "绑定网卡 / IP",
        kind: Kind::Text,
        hint: "留空自动；多网卡机器可以填具体 IP",
    },
    Field {
        key: "optionalLiveApiHost",
        default_key: "liveApiHost",
        group: "网络",
        label: "直播 API Host",
        kind: Kind::Text,
        hint: "一般不用改，镜像站才需要",
    },
    Field {
        key: "optionalCookie",
        default_key: "cookie",
        group: "网络",
        label: "Cookie",
        kind: Kind::Multiline,
        hint: "需要录粉丝可见/付费直播时才用",
    },
    // ---------- 时序 ----------
    Field {
        key: "optionalTimingCheckInterval",
        default_key: "timingCheckInterval",
        group: "时序（高级）",
        label: "开播检查间隔",
        kind: Kind::UInt {
            min: 30,
            max: 3600,
            step: 10,
            unit: "秒",
        },
        hint: "",
    },
    Field {
        key: "optionalTimingApiTimeout",
        default_key: "timingApiTimeout",
        group: "时序（高级）",
        label: "API 超时",
        kind: Kind::UInt {
            min: 1000,
            max: 60_000,
            step: 500,
            unit: "毫秒",
        },
        hint: "",
    },
    Field {
        key: "optionalTimingStreamRetry",
        default_key: "timingStreamRetry",
        group: "时序（高级）",
        label: "录制重试间隔",
        kind: Kind::UInt {
            min: 1000,
            max: 60_000,
            step: 500,
            unit: "毫秒",
        },
        hint: "",
    },
    Field {
        key: "optionalTimingStreamRetryNoQn",
        default_key: "timingStreamRetryNoQn",
        group: "时序（高级）",
        label: "无匹配画质重试",
        kind: Kind::UInt {
            min: 10,
            max: 600,
            step: 10,
            unit: "秒",
        },
        hint: "没找到指定画质时多久再试",
    },
    Field {
        key: "optionalTimingStreamConnect",
        default_key: "timingStreamConnect",
        group: "时序（高级）",
        label: "连接超时",
        kind: Kind::UInt {
            min: 1000,
            max: 60_000,
            step: 500,
            unit: "毫秒",
        },
        hint: "",
    },
    Field {
        key: "optionalTimingDanmakuRetry",
        default_key: "timingDanmakuRetry",
        group: "时序（高级）",
        label: "弹幕重连间隔",
        kind: Kind::UInt {
            min: 1000,
            max: 60_000,
            step: 500,
            unit: "毫秒",
        },
        hint: "",
    },
    Field {
        key: "optionalTimingWatchdogTimeout",
        default_key: "timingWatchdogTimeout",
        group: "时序（高级）",
        label: "接收数据超时",
        kind: Kind::UInt {
            min: 1000,
            max: 60_000,
            step: 500,
            unit: "毫秒",
        },
        hint: "超过这个时间没收到数据就判定断流",
    },
    // ---------- 脚本 ----------
    Field {
        key: "optionalUserScript",
        default_key: "userScript",
        group: "脚本（高级）",
        label: "用户脚本",
        kind: Kind::Multiline,
        hint: "官方核心用 Jint 跑这段 JS；Rust 核心没有 JS 运行时，填了不会执行",
    },
    Field {
        key: "optionalPostProcessCommand",
        default_key: "postProcessCommand",
        group: "脚本（高级）",
        label: "录制后处理命令（Rust 核心）",
        kind: Kind::Multiline,
        hint: "每段录完 / 整轮结束各执行一次外部命令。占位符：{file} {filename} {dir} {roomId} {name} {title} {duration} {size} {event}。例：ffmpeg -y -i {file} -c copy {dir}\\{filename}.mp4",
    },
];

/// Rust 核心**真的不读**的配置项：键 → 一句话说明。
///
/// 这些字段仍然能存能读（保证和官方 config.json 互通、GUI 不会报错），
/// 但核心侧不会产生任何效果。设置界面会把它们标成灰并附上原因，
/// 免得用户改了半天空转。
///
/// 核心这几年把原来「暂不支持」的项一条条补上了，这张表跟着缩到只剩脚本：
/// 标题切段（recorder.rs 读 `cuttingByTitle`）、封面（`save_cover_file`）、
/// 画质偏好（`parse_allowed_qn` + `play_url_with`）、FLV 三个开关
/// （`record_session` 的 split_on_script_tag / metadata）、弹幕原始行、
/// 传输模式与登录态认证、apiHost / 系统代理 / 绑定地址 / 地址族、
/// 以及全部 timing* 项，核心里都有对应读取点。**以后再补一个，就从这里删一条**。
pub const UNSUPPORTED: &[(&str, &str)] = &[
    // 脚本：C# 核心内置 Jint 跑 JS，Rust 核心没有 JS 运行时
    (
        "optionalUserScript",
        "Rust 核心没有 JS 运行时，脚本不会执行；请改用「录制后处理命令」",
    ),
];

/// 该字段在 Rust 核心下是否无效；返回原因
pub fn unsupported_reason(key: &str) -> Option<&'static str> {
    UNSUPPORTED
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, why)| *why)
}

pub fn find(key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|f| f.key == key)
}

/// 房间级设置能覆盖的字段。核心的 RoomConfig 没有文件名模板，
/// 所以「命名规范」只能全局设置，这里也不列。
pub const ROOM_FIELD_KEYS: &[&str] = &[
    "optionalRecordMode",
    "optionalCuttingMode",
    "optionalCuttingNumber",
    "optionalCuttingByTitle",
    "optionalSaveStreamCover",
    "optionalRecordingQuality",
    "optionalFlvProcessorSplitOnScriptTag",
    "optionalFlvProcessorDisableSplitOnH264AnnexB",
    "optionalTitleFilterPatterns",
    "optionalRecordDanmaku",
    "optionalRecordDanmakuRaw",
    "optionalRecordDanmakuSuperChat",
    "optionalRecordDanmakuGift",
    "optionalRecordDanmakuGuard",
];

pub fn room_fields() -> impl Iterator<Item = &'static Field> {
    ROOM_FIELD_KEYS.iter().filter_map(|key| find(key))
}

/// 全局配置里某个字段「当前生效」的值：有覆盖就用覆盖值，否则用默认值
pub fn effective_global(global: &Value, defaults: &Value, field: &Field) -> Value {
    let (enabled, value) = read_field(global, field);
    if enabled && !value.is_null() {
        value
    } else {
        read_default(defaults, field)
    }
}

/// 从配置 JSON 里读出 (是否覆盖, 当前值)；结构不对时退回「未覆盖」
pub fn read_field(cfg: &Value, field: &Field) -> (bool, Value) {
    let node = cfg.get(field.key);
    let has_value = node
        .and_then(|n| n.get("hasValue"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let value = node
        .and_then(|n| n.get("value"))
        .cloned()
        .unwrap_or(Value::Null);
    (has_value, value)
}

/// 默认值：/api/config/default 里是扁平结构
pub fn read_default(defaults: &Value, field: &Field) -> Value {
    defaults
        .get(field.default_key)
        .cloned()
        .unwrap_or(Value::Null)
}

/// 把界面上的字段打包成 POST /api/config/global 的请求体
pub fn build_patch(fields: &[(String, bool, Value)]) -> Value {
    let mut map = Map::new();
    for (key, enabled, value) in fields {
        map.insert(
            key.clone(),
            if *enabled {
                json!({ "hasValue": true, "value": value })
            } else {
                json!({ "hasValue": false })
            },
        );
    }
    Value::Object(map)
}

/// 布尔值显示成「开启 / 关闭」
pub fn bool_text(v: &Value) -> &'static str {
    if v.as_bool().unwrap_or(false) {
        "开启"
    } else {
        "关闭"
    }
}

/// 枚举值转文字
pub fn enum_text(kind: Kind, v: &Value) -> String {
    if let Kind::Enum(options) = kind {
        let n = v.as_i64().unwrap_or(0);
        options
            .iter()
            .find(|(_, val)| *val == n)
            .map(|(label, _)| (*label).to_string())
            .unwrap_or_else(|| n.to_string())
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{FIELDS, UNSUPPORTED, unsupported_reason};

    /// 表里的键必须都是真字段，否则那行黄字永远不会出现（写错的死配置）
    #[test]
    fn unsupported_keys_exist_in_fields() {
        for (k, _) in UNSUPPORTED {
            assert!(
                FIELDS.iter().any(|f| f.key == *k),
                "UNSUPPORTED 里的 {k} 不是真实字段"
            );
        }
    }

    /// 核心已经读了的项不许再挂「不生效」——这张表曾经把 21 条已经实现的项
    /// 全标成无效，用户按提示以为改了没用，实际早就生效了。
    #[test]
    fn implemented_keys_are_not_marked_unsupported() {
        // 每一条都能在 rs-rec-core 里找到读取点，注释里写了文件名
        let implemented = [
            "optionalCuttingByTitle",   // recorder: eff_bool("cuttingByTitle")
            "optionalSaveStreamCover",  // recorder: save_cover_file
            "optionalRecordingQuality", // recorder: parse_allowed_qn
            "optionalFlvProcessorSplitOnScriptTag", // recorder: split_on_script_tag
            "optionalFlvProcessorDisableSplitOnH264AnnexB",
            "optionalFlvWriteMetadata",    // recorder: meta_info
            "optionalTitleFilterPatterns", // recorder: 标题黑名单
            "optionalRecordDanmakuRaw",    // recorder: eff_overridden("recordDanmakuRaw")
            "optionalDanmakuTransport",    // recorder: eff_i64("danmakuTransport")
            "optionalDanmakuAuthenticateWithStreamerUid", // main: DmCfg.auth_with_streamer_uid
            "optionalLiveApiHost",         // main: bili::set_api_host
            "optionalNetworkTransportUseSystemProxy", // bili: use_system_proxy
            "optionalNetworkTransportBindAddress", // bili: str_opt("networkTransportBindAddress")
            "optionalNetworkTransportAllowedAddressFamily", // main: address_family 快照
            "optionalTimingCheckInterval", // recorder: check_interval
            "optionalTimingApiTimeout",    // bili: api_timeout
            "optionalTimingStreamRetry",   // recorder: stream_retry
            "optionalTimingStreamRetryNoQn", // recorder: no_qn_delay
            "optionalTimingStreamConnect", // bili: connect_timeout
            "optionalTimingDanmakuRetry",  // main: retry_ms
            "optionalTimingWatchdogTimeout", // recorder: watchdog
        ];
        for k in implemented {
            assert!(
                unsupported_reason(k).is_none(),
                "{k} 核心已经实现了，不该再挂黄字"
            );
        }
        // 只剩 JS 脚本一条：C# 内置 Jint，Rust 核心没有 JS 运行时
        assert_eq!(
            UNSUPPORTED.len(),
            1,
            "又有项被标成不生效了，先确认核心里真的没读"
        );
        assert!(unsupported_reason("optionalUserScript").is_some());
    }
}
