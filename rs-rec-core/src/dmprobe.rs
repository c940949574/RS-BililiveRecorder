//! `dmprobe` 子命令：按 C# 核心那套流程连一次弹幕，只统计不落盘。
//!
//! 用法：`rs-rec-core.exe dmprobe <房间号> [秒数] [config.json 路径]`
//! 存在的意义是能在一个完全独立的进程里验证取 token / 认证 / 解包整条链路，
//! 不用去碰正在录制的那个核心进程。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::danmaku;
use crate::ws::{Family, Ws};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const API_HOST: &str = "https://api.live.bilibili.com";
const DEFAULT_CONFIG: &str = r"E:\rs录播姬\data\config.json";

fn cookie_get(cookie: &str, key: &str) -> Option<String> {
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            if k == key {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn read_cookie(path: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读配置 {path} 失败: {e}"))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("配置不是 JSON: {e}"))?;
    v["global"]["Cookie"]["Value"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| "配置里没有 global.Cookie.Value".to_string())
}

pub fn run(args: &[String]) -> i32 {
    let room: i64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(545068);
    let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(75);
    let cfg_path = args.get(2).map(|s| s.as_str()).unwrap_or(DEFAULT_CONFIG);

    println!("房间 {room}，跑 {secs}s，配置 {cfg_path}");
    let cookie = match read_cookie(cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let uid: i64 = cookie_get(&cookie, "DedeUserID")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let buvid = cookie_get(&cookie, "buvid3").unwrap_or_default();
    println!("登录态: uid>0={} buvid3 长度={}", uid > 0, buvid.len());

    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("构造 HTTP 客户端失败: {e}");
            return 2;
        }
    };
    let info = match crate::wbi::fetch_danmu_info(&client, API_HOST, room, &cookie, UA) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("要 token 失败: {e}");
            return 3;
        }
    };
    println!(
        "token 长度={} 服务器={}:{}",
        info.token.len(),
        info.host,
        info.port
    );

    let mut ws = match Ws::connect_wss(
        &info.host,
        info.port,
        "/sub",
        UA,
        "https://live.bilibili.com",
        Family::Any,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("连弹幕服务器失败: {e}");
            return 4;
        }
    };
    println!("ws 已连上 {}", info.host);

    let auth = serde_json::json!({
        "uid": uid,
        "roomid": room,
        "protover": 2,
        "buvid": buvid,
        "platform": "web",
        "type": 2,
        "key": info.token,
    });
    if let Err(e) = ws.send_binary(&danmaku::build_packet(7, 1, auth.to_string().as_bytes())) {
        eprintln!("发认证包失败: {e}");
        return 4;
    }
    if let Err(e) = ws.send_binary(&danmaku::build_packet(2, 1, b"")) {
        eprintln!("发心跳失败: {e}");
        return 4;
    }

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut last_ping = Instant::now();
    let mut buf: Vec<u8> = Vec::new();
    let mut broken = 0u64;
    let mut cmds: HashMap<String, u64> = HashMap::new();
    let mut samples: Vec<String> = Vec::new();

    while Instant::now() < deadline {
        if last_ping.elapsed() >= Duration::from_secs(30) {
            let _ = ws.send_binary(&danmaku::build_packet(2, 1, b""));
            last_ping = Instant::now();
        }
        match ws.read_message(Duration::from_millis(500)) {
            Ok(Some(data)) => buf.extend_from_slice(&data),
            Ok(None) => continue,
            Err(e) => {
                println!("连接断开: {e}");
                break;
            }
        }
        for p in danmaku::drain_packets(&mut buf, &mut broken) {
            if p.action != 5 {
                continue;
            }
            let Ok(s) = std::str::from_utf8(&p.body) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else {
                continue;
            };
            let raw = v["cmd"].as_str().unwrap_or("?");
            let key = raw.split(':').next().unwrap_or(raw).to_string();
            *cmds.entry(key.clone()).or_insert(0) += 1;
            // RS_DM_DUMP=CMD前缀 时把该类的原始 JSON 打出来，用来核对新消息的结构
            if let Ok(prefix) = std::env::var("RS_DM_DUMP") {
                if !prefix.is_empty() && key.starts_with(&prefix) && samples.len() < 40 {
                    println!("[dump {key}] {}", &s[..s.len().min(1200)]);
                }
            }
            if key == "DANMU_MSG" && samples.len() < 5 {
                let text = v["info"][1].as_str().unwrap_or("");
                let user = v["info"][2][1].as_str().unwrap_or("");
                samples.push(format!("{user}: {text}"));
            }
            // 进场事件解析的对拍：pb 解不出来会打出「解析失败」，能解就带上昵称和文本
            if key.starts_with("INTERACT_WORD") && samples.len() < 8 {
                samples.push(match crate::dmlog::parse_event(s) {
                    Some(ev) => format!("[interact] {ev:?}"),
                    None => "[interact] 解析失败".to_string(),
                });
            }
        }
    }

    let mut list: Vec<(String, u64)> = cmds.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1));
    println!("--- {secs}s 统计（拆包异常 {broken}）---");
    for (k, n) in &list {
        print!("{k}={n}  ");
    }
    println!();
    println!("--- 前几条弹幕 ---");
    for s in &samples {
        println!("{s}");
    }

    let danmu = list
        .iter()
        .find(|(k, _)| k == "DANMU_MSG")
        .map(|(_, n)| *n)
        .unwrap_or(0);
    if danmu > 0 {
        0
    } else {
        println!("没收到 DANMU_MSG");
        5
    }
}
