//! 配置接口兼容层：对齐 C# 核心的 `/api/config/*` 与 `/api/room/{id}/config`。
//!
//! 这里有两层格式，千万别混：
//!
//! - **磁盘 `config.json`**：PascalCase 键 + `{"HasValue": bool, "Value": any}`，是 C# 的序列化产物
//! - **HTTP API**：camelCase 键 + `{"hasValue": bool, "value": any}`，是 GUI 读写的形态
//!
//! 核心真正消费的只有分段三项（mode / number / byTitle）；其余 30 多个字段原样存取，
//! 保证 GUI「改完再读」拿到一致的结果，也保证 C# 核心和 Rust 核心能共用同一个 config.json。

use serde_json::{json, Map, Value};
use std::path::Path;

/// `/api/config/default`：照抄 C# 核心的实测输出，别自己编
pub fn defaults() -> Value {
    json!({
        "recordMode": 0,
        "cuttingMode": 0,
        "cuttingNumber": 100,
        "cuttingByTitle": false,
        "recordDanmaku": false,
        "recordDanmakuRaw": false,
        "recordDanmakuSuperChat": true,
        "recordDanmakuGift": false,
        "recordDanmakuGuard": true,
        "saveStreamCover": false,
        "recordingQuality": "avc10000,hevc10000",
        "fileNameRecordTemplate": "{{ roomId }}-{{ name | unescape }}/录制-{{ roomId }}-{{ \"now\" | time_zone: \"Asia/Shanghai\" | format_date: \"yyyyMMdd-HHmmss-fff\" }}-{{ title | unescape }}.flv",
        "flvProcessorSplitOnScriptTag": false,
        "flvProcessorDisableSplitOnH264AnnexB": false,
        "flvWriteMetadata": true,
        "titleFilterPatterns": "",
        "webHookUrls": "",
        "webHookUrlsV2": "",
        "wpfShowTitleAndArea": true,
        "wpfNotifyStreamStart": false,
        "cookie": "",
        "liveApiHost": "https://api.live.bilibili.com",
        "timingCheckInterval": 180,
        "timingApiTimeout": 10000,
        "timingStreamRetry": 6000,
        "timingStreamRetryNoQn": 90,
        "timingStreamConnect": 5000,
        "timingDanmakuRetry": 9000,
        "timingWatchdogTimeout": 10000,
        "recordDanmakuFlushInterval": 20,
        "danmakuTransport": 3,
        "danmakuAuthenticateWithStreamerUid": false,
        "networkTransportUseSystemProxy": false,
        "networkTransportAllowedAddressFamily": 0,
        "networkTransportBindAddress": "",
        "userScript": ""
    })
}

/// `optionalCuttingMode` → `CuttingMode`。不是 optional 前缀的返回 None。
pub fn api_key_to_file(api: &str) -> Option<String> {
    api.strip_prefix("optional").map(|s| s.to_string())
}

/// `CuttingMode` → `optionalCuttingMode`
pub fn file_key_to_api(file: &str) -> String {
    format!("optional{}", file)
}

/// `cuttingMode` → `CuttingMode`（只抬首字母，其余不动）
fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// 全局配置的容器，内部统一存 API 形态
#[derive(Debug, Default, Clone)]
pub struct ConfigStore {
    global: Map<String, Value>,
}

impl ConfigStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 从 config.json 的根对象解析 global 段（PascalCase → API 形态）
    pub fn from_root(root: &Value) -> Self {
        let mut global = Map::new();
        if let Some(obj) = root.get("global").and_then(|g| g.as_object()) {
            for (k, v) in obj {
                let has_value = v
                    .get("HasValue")
                    .or_else(|| v.get("hasValue"))
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                let value = v
                    .get("Value")
                    .or_else(|| v.get("value"))
                    .cloned()
                    .unwrap_or(Value::Null);
                global.insert(file_key_to_api(k), json!({ "hasValue": has_value, "value": value }));
            }
        }
        Self { global }
    }

    /// `/api/config/global` 的响应：以默认表的键为全集，缺的补 `hasValue=false`
    pub fn api_view(&self) -> Value {
        let mut out = Map::new();
        let d = defaults();
        if let Some(obj) = d.as_object() {
            for k in obj.keys() {
                let api_key = file_key_to_api(&upper_first(k));
                match self.global.get(&api_key) {
                    Some(v) => {
                        out.insert(api_key, v.clone());
                    }
                    None => {
                        out.insert(api_key, json!({ "hasValue": false, "value": Value::Null }));
                    }
                }
            }
        }
        // 文件里有、默认表里没有的，也一并透出
        for (k, v) in &self.global {
            out.entry(k.clone()).or_insert_with(|| v.clone());
        }
        Value::Object(out)
    }

    /// 应用一次 POST 的补丁。只认 `optionalXxx`，别的一律忽略。
    pub fn patch(&mut self, patch: &Value) {
        let Some(obj) = patch.as_object() else { return };
        for (k, v) in obj {
            if !k.starts_with("optional") {
                continue;
            }
            let has_value = v.get("hasValue").and_then(|b| b.as_bool()).unwrap_or(false);
            let value = v.get("value").cloned().unwrap_or(Value::Null);
            self.global.insert(k.clone(), json!({ "hasValue": has_value, "value": value }));
        }
    }

    /// 取某个字段「被覆盖且非空」的值。
    ///
    /// **`api_key` 必须是完整键名（`optionalXxx`），本方法不做任何前缀/大小写转换。**
    /// 传 camelCase 名会静默返回 `None`——读不到覆盖值又走回默认逻辑，症状是
    /// “配置明明填了却不生效”。要么用 `with_default`，要么自己补 `optional` 前缀。
    pub fn overridden(&self, api_key: &str) -> Option<&Value> {
        let node = self.global.get(api_key)?;
        if node.get("hasValue").and_then(|b| b.as_bool()).unwrap_or(false) {
            let v = node.get("value")?;
            if v.is_null() {
                None
            } else {
                Some(v)
            }
        } else {
            None
        }
    }

    /// 通用取值：覆盖值优先，否则回落到默认表。
    ///
    /// 调用方传 camelCase 名（与默认表一致）；磁盘/API 里的覆盖形态是 `optional` + 首字母大写，
    /// 这里统一转换，避免调用处自己拼前缀拼错（拼错就永远读不到覆盖值）。
    fn with_default<T>(
        &self,
        api_key: &str,
        pick: impl Fn(&Value) -> Option<T>,
        fallback: T,
    ) -> T {
        let opt_key = file_key_to_api(&upper_first(api_key));
        if let Some(v) = self.overridden(&opt_key).and_then(&pick) {
            return v;
        }
        let d = defaults();
        d.get(api_key).and_then(&pick).unwrap_or(fallback)
    }

    pub fn bool_opt(&self, api_key: &str) -> bool {
        self.with_default(api_key, |v| v.as_bool(), false)
    }

    pub fn i64_opt(&self, api_key: &str) -> i64 {
        self.with_default(api_key, |v| v.as_i64(), 0)
    }

    pub fn str_opt(&self, api_key: &str) -> String {
        self.with_default(api_key, |v| v.as_str().map(|s| s.to_string()), String::new())
    }

    /// 分段策略：覆盖值优先，否则回落到默认表
    pub fn cutting_limits(&self) -> crate::session::Limits {
        let d = defaults();
        let mode = self
            .overridden("optionalCuttingMode")
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| d.get("cuttingMode").and_then(|v| v.as_i64()).unwrap_or(0));
        let number = self
            .overridden("optionalCuttingNumber")
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| d.get("cuttingNumber").and_then(|v| v.as_i64()).unwrap_or(100))
            .max(1) as u64;
        match mode {
            1 => crate::session::Limits {
                max_secs: Some((number * 60) as f64),
                max_bytes: None,
            },
            2 => crate::session::Limits {
                max_secs: None,
                max_bytes: Some(number * 1_048_576),
            },
            _ => crate::session::Limits::default(),
        }
    }

    /// 写回 config.json 的 global 段（PascalCase + HasValue/Value）。rooms 段保持原样。
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let mut root: Value = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| json!({ "version": "2.14.0", "global": {}, "rooms": [] }));
        if !root.is_object() {
            root = json!({ "version": "2.14.0", "global": {}, "rooms": [] });
        }
        let mut g = Map::new();
        for (api_key, node) in &self.global {
            let Some(file_key) = api_key_to_file(api_key) else { continue };
            let has_value = node.get("hasValue").and_then(|b| b.as_bool()).unwrap_or(false);
            let value = node.get("value").cloned().unwrap_or(Value::Null);
            g.insert(file_key, json!({ "HasValue": has_value, "Value": value }));
        }
        root["global"] = Value::Object(g);
        let text = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| e.to_string())
    }
}

/// 把房间列表写回 config.json 的 rooms 段，global 段保持文件里原样。
///
/// 房间条目沿用 C# 的形态：`{"RoomId": {...}, "AutoRecord": {...}}`。
/// 不加这一步的话，GUI 里加房间/删房间只改内存，重启就丢——界面上一切正常，
/// 只有重启才暴露，属于最难发现的那类洞。
pub fn save_rooms(path: &Path, rooms: &[(i64, bool)]) -> Result<(), String> {
    let mut root: Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({ "version": "2.14.0", "global": {}, "rooms": [] }));
    if !root.is_object() {
        root = json!({ "version": "2.14.0", "global": {}, "rooms": [] });
    }
    let arr: Vec<Value> = rooms
        .iter()
        .map(|(id, auto)| {
            json!({
                "RoomId": { "HasValue": true, "Value": id },
                "AutoRecord": { "HasValue": true, "Value": auto }
            })
        })
        .collect();
    root["rooms"] = Value::Array(arr);
    let text = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_conversion_roundtrip() {
        assert_eq!(api_key_to_file("optionalCuttingMode").as_deref(), Some("CuttingMode"));
        assert_eq!(file_key_to_api("CuttingMode"), "optionalCuttingMode");
        assert_eq!(upper_first("cuttingMode"), "CuttingMode");
        assert_eq!(api_key_to_file("cuttingMode"), None);
    }

    #[test]
    fn parse_csharp_file_format() {
        let root = json!({
            "global": {
                "CuttingMode": { "HasValue": true, "Value": 1 },
                "CuttingNumber": { "HasValue": true, "Value": 39 },
                "Cookie": { "HasValue": false, "Value": null }
            },
            "rooms": []
        });
        let s = ConfigStore::from_root(&root);
        assert_eq!(s.overridden("optionalCuttingMode").and_then(|v| v.as_i64()), Some(1));
        assert_eq!(s.overridden("optionalCuttingNumber").and_then(|v| v.as_i64()), Some(39));
        assert!(s.overridden("optionalCookie").is_none());
        // 1 → 按时间，39 分钟
        assert_eq!(s.cutting_limits().max_secs, Some(39.0 * 60.0));
    }

    #[test]
    fn patch_then_view() {
        let mut s = ConfigStore::new();
        s.patch(&json!({
            "optionalCuttingMode": { "hasValue": true, "value": 2 },
            "optionalCuttingNumber": { "hasValue": true, "value": 300 },
            "autoRecord": { "hasValue": true, "value": true }
        }));
        // autoRecord 不是 optional 前缀，必须被忽略
        assert_eq!(s.overridden("optionalCuttingMode").and_then(|v| v.as_i64()), Some(2));
        let lim = s.cutting_limits();
        assert_eq!(lim.max_bytes, Some(300 * 1_048_576));
        assert!(lim.max_secs.is_none());
        let view = s.api_view();
        // 默认表的键必须全在
        assert!(view.get("optionalRecordMode").is_some());
        assert_eq!(
            view.get("optionalCuttingMode").and_then(|v| v.get("hasValue")).and_then(|b| b.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn unset_falls_back_to_default() {
        let s = ConfigStore::new();
        // 默认不分段
        assert!(s.cutting_limits().max_secs.is_none());
        assert!(s.cutting_limits().max_bytes.is_none());
    }
}

#[cfg(test)]
mod key_name_tests {
    use super::*;

    /// 锁死这个坑：overridden 只认完整键名，传 camelCase 会静默读不到。
    /// 一旦有人给 overridden 加了自动转换，这条会失败——那是行为变更，要显式决策。
    #[test]
    fn overridden_requires_full_optional_key() {
        let mut s = ConfigStore::default();
        let patch = serde_json::json!({
            "optionalRecordingQuality": { "hasValue": true, "value": "avc400" }
        });
        s.patch(&patch);

        assert!(s.overridden("recordingQuality").is_none(), "camelCase 不应命中");
        assert_eq!(
            s.overridden("optionalRecordingQuality").and_then(|v| v.as_str()),
            Some("avc400")
        );
    }
}
