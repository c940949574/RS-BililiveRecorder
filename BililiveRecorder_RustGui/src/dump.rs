//! 不开界面的排错命令：把「读设置 → 打包 → 回写」这条链路单独跑一遍。
//!
//! 从 main.rs 的 `main()` 里搬出来，`--dump-settings` / `--dump-room` 都落到这里。
//! 打印的是原始文本，方便直接在 PowerShell 里看。

use crate::{ApiClient, App, TEMPLATE_FIELD, config};
use serde_json::Value;

fn client_for(api: Option<String>) -> ApiClient {
    let mut cfg = App::load_settings();
    if let Some(url) = api {
        cfg.base_url = url;
    }
    let user = if cfg.username.is_empty() {
        None
    } else {
        Some(cfg.username.clone())
    };
    let pass = if cfg.password.is_empty() {
        None
    } else {
        Some(cfg.password.clone())
    };
    ApiClient::new(cfg.base_url.clone(), user, pass)
}

pub fn dump_settings(api: Option<String>) {
    let client = client_for(api);
    let global = match client.get_global_config() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读取核心设置失败：{e}");
            std::process::exit(1);
        }
    };
    let defaults = client.get_default_config().unwrap_or(Value::Null);
    let mut items = Vec::new();
    for field in config::FIELDS {
        let (enabled, value) = config::read_field(&global, field);
        let default = config::read_default(&defaults, field);
        let shown = if enabled && !value.is_null() {
            value
        } else {
            default.clone()
        };
        println!(
            "{}\t覆盖={}\t值={}\t默认={}",
            field.key, enabled, shown, default
        );
        items.push((field.key.to_string(), enabled, shown));
    }
    let patch = config::build_patch(&items);
    println!("PATCH={patch}");

    let template = items
        .iter()
        .find(|(key, _, _)| key == TEMPLATE_FIELD)
        .map(|(_, _, value)| value.as_str().unwrap_or_default().to_string())
        .unwrap_or_default();
    match client.generate_file_name(&template) {
        Ok(check) => println!("模板测试：ok={} 路径={}", check.ok, check.relative),
        Err(e) => println!("模板测试失败：{e}"),
    }

    match client.set_global_config(&patch) {
        Ok(_) => println!("回写成功"),
        Err(e) => println!("回写失败：{e}"),
    }
}

pub fn dump_room(room_id: i64, api: Option<String>) {
    let client = client_for(api);
    let room_cfg = match client.get_room_config(room_id) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读取房间 {room_id} 的设置失败：{e}");
            std::process::exit(1);
        }
    };
    let global = client.get_global_config().unwrap_or(Value::Null);
    let defaults = client.get_default_config().unwrap_or(Value::Null);
    let mut items = Vec::new();
    for field in config::room_fields() {
        let (enabled, value) = config::read_field(&room_cfg, field);
        let inherited = config::effective_global(&global, &defaults, field);
        let shown = if enabled && !value.is_null() {
            value
        } else {
            inherited.clone()
        };
        println!(
            "{}\t覆盖={}\t值={}\t全局={}",
            field.key, enabled, shown, inherited
        );
        items.push((field.key.to_string(), enabled, shown));
    }
    let mut body = config::build_patch(&items);
    if let Value::Object(map) = &mut body {
        map.insert(
            "autoRecord".to_string(),
            Value::Bool(
                room_cfg
                    .get("autoRecord")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            ),
        );
    }
    println!("PATCH={body}");
    match client.set_room_config(room_id, &body) {
        Ok(_) => println!("回写成功"),
        Err(e) => println!("回写失败：{e}"),
    }
}
