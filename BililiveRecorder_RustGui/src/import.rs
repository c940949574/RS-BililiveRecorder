//! 导入旧的录制核心配置（config.json 迁移）。
//!
//! 两种粒度：
//! - `import_core_config`：整份覆盖，覆盖前留 `config.json.bak-时间` 备份
//! - `import_core_rooms`：只把旧文件里的房间合并进来，保留现有的全局设置
//!
//! 从 main.rs 搬出来，主文件只负责调用；这里自带单测。

use crate::util::chrono_like_stamp;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// 整份导入：校验像不像核心配置 → 备份现有 → 覆盖。
pub fn import_core_config(src: &Path, target: &Path) -> Result<Option<PathBuf>, String> {
    let text =
        std::fs::read_to_string(src).map_err(|e| format!("读取 {} 失败：{e}", src.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("不是合法的 JSON：{e}"))?;
    let looks_core = v.get("Global").is_some()
        || v.get("Rooms").is_some()
        || v.get("global").is_some()
        || v.get("rooms").is_some();
    if !looks_core {
        return Err("文件里没有 Global / Rooms，不像是录制核心的 config.json".into());
    }
    let dir = target
        .parent()
        .ok_or_else(|| "目标路径没有父目录".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败：{e}", dir.display()))?;
    let backup = if target.exists() {
        let b = dir.join(format!("config.json.bak-{}", chrono_like_stamp()));
        std::fs::copy(target, &b).map_err(|e| format!("备份现有配置失败：{e}"))?;
        Some(b)
    } else {
        None
    };
    std::fs::copy(src, target).map_err(|e| format!("写入 {} 失败：{e}", target.display()))?;
    Ok(backup)
}

/// 从配置里的房间对象取出房间号，兼容 数字 / {"Value": n} / {"HasValue":true,"Value":n} 三种写法
pub fn config_room_id(room: &Value) -> Option<i64> {
    let raw = room
        .get("RoomId")
        .or_else(|| room.get("roomId"))
        .or_else(|| room.get("room_id"))?;
    if let Some(n) = raw.as_i64() {
        return Some(n);
    }
    if let Some(n) = raw.as_u64() {
        return Some(n as i64);
    }
    let inner = raw.get("Value").or_else(|| raw.get("value"))?;
    inner.as_i64().or_else(|| inner.as_u64().map(|u| u as i64))
}

/// 只导入旧配置里的房间：保留现有全局设置，按房间号去重后追加。
/// 返回 (新增数, 跳过数, 备份文件)
pub fn import_core_rooms(
    src: &Path,
    target: &Path,
) -> Result<(usize, usize, Option<PathBuf>), String> {
    let text =
        std::fs::read_to_string(src).map_err(|e| format!("读取 {} 失败：{e}", src.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("不是合法的 JSON：{e}"))?;
    let incoming = v
        .get("Rooms")
        .or_else(|| v.get("rooms"))
        .and_then(|r| r.as_array())
        .cloned()
        .ok_or_else(|| "文件里没有 Rooms / rooms 数组".to_string())?;
    if incoming.is_empty() {
        return Err("这个配置里没有房间".into());
    }

    let mut current: Value = if target.exists() {
        let t = std::fs::read_to_string(target).map_err(|e| format!("读取现有配置失败：{e}"))?;
        serde_json::from_str(&t).map_err(|e| format!("现有配置不是合法 JSON：{e}"))?
    } else {
        json!({ "version": 3, "global": {}, "rooms": [] })
    };

    // 跟着现有文件的大小写走，避免凭空多出一个 Rooms 键
    let key = if current.get("rooms").is_some() {
        "rooms"
    } else {
        "Rooms"
    };
    let mut merged: Vec<Value> = match current.get(key) {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let mut have: Vec<i64> = merged.iter().filter_map(config_room_id).collect();

    let mut added = 0usize;
    let mut skipped = 0usize;
    for room in incoming {
        match config_room_id(&room) {
            Some(id) if !have.contains(&id) => {
                have.push(id);
                merged.push(room);
                added += 1;
            }
            _ => skipped += 1,
        }
    }
    if added == 0 {
        return Ok((0, skipped, None));
    }

    current[key] = Value::Array(merged);
    let dir = target
        .parent()
        .ok_or_else(|| "目标路径没有父目录".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败：{e}", dir.display()))?;
    let backup = if target.exists() {
        let b = dir.join(format!("config.json.bak-{}", chrono_like_stamp()));
        std::fs::copy(target, &b).map_err(|e| format!("备份现有配置失败：{e}"))?;
        Some(b)
    } else {
        None
    };
    let out = serde_json::to_string_pretty(&current).map_err(|e| format!("序列化配置失败：{e}"))?;
    std::fs::write(target, out).map_err(|e| format!("写入 {} 失败：{e}", target.display()))?;
    Ok((added, skipped, backup))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_core_rooms_keeps_global_and_appends_new() {
        let dir = std::env::temp_dir().join(format!("rs-import-rooms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cur = dir.join("data").join("config.json");
        std::fs::create_dir_all(cur.parent().unwrap()).unwrap();
        let src = dir.join("old.json");

        let current = r#"{"version":3,"global":{"cuttingNumber":39},"rooms":[{"RoomId":{"HasValue":true,"Value":111},"AutoRecord":{"HasValue":true}}]}"#;
        std::fs::write(&cur, current).unwrap();
        let incoming =
            r#"{"Rooms":[{"RoomId":111},{"RoomId":{"Value":222}}],"Global":{"cuttingNumber":5}}"#;
        std::fs::write(&src, incoming).unwrap();

        let (added, skipped, backup) = import_core_rooms(&src, &cur).unwrap();
        assert_eq!((added, skipped), (1, 1));
        assert!(backup.is_some(), "覆盖前要留备份");
        assert_eq!(std::fs::read_to_string(backup.unwrap()).unwrap(), current);

        let merged: Value = serde_json::from_str(&std::fs::read_to_string(&cur).unwrap()).unwrap();
        // 全局设置保持原有，不被旧文件的 Global 覆盖
        assert_eq!(merged["global"]["cuttingNumber"], 39);
        let rooms = merged["rooms"].as_array().unwrap();
        assert_eq!(rooms.len(), 2);
        assert_eq!(config_room_id(&rooms[1]), Some(222));

        // 再导一次：没有新房间，不应写文件
        let again = import_core_rooms(&src, &cur).unwrap();
        assert_eq!(again.0, 0);
        assert!(again.2.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_core_config_backs_up_and_copies() {
        let dir = std::env::temp_dir().join(format!("rs-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("old.json");
        let target = dir.join("data").join("config.json");

        let first = r#"{"Global":{"CuttingMode":1},"Rooms":[{"RoomId":123}]}"#;
        std::fs::write(&src, first).unwrap();
        assert!(import_core_config(&src, &target).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), first);

        let second = r#"{"Global":{"CuttingMode":2},"Rooms":[]}"#;
        std::fs::write(&src, second).unwrap();
        let backup = import_core_config(&src, &target)
            .unwrap()
            .expect("第二次导入要留下备份");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), first);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), second);

        // 界面设置文件不能被当成核心配置导入
        std::fs::write(&src, r#"{"baseUrl":"http://localhost:2356"}"#).unwrap();
        assert!(import_core_config(&src, &target).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), second);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn room_id_accepts_all_three_shapes() {
        let plain: Value = json!({"RoomId": 123});
        let wrapped: Value = json!({"roomId": {"Value": 456}});
        let full: Value = json!({"RoomId": {"HasValue": true, "Value": 789}});
        assert_eq!(config_room_id(&plain), Some(123));
        assert_eq!(config_room_id(&wrapped), Some(456));
        assert_eq!(config_room_id(&full), Some(789));
        assert_eq!(config_room_id(&json!({"Name": "x"})), None);
    }
}
