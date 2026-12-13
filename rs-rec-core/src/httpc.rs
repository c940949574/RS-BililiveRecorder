//! 极简 HTTP 客户端：只够拉 B 站接口和测试流地址用。
//! 不引 reqwest 的原因和服务器一侧一样——编译快、二进制小，
//! 而我们需要的能力就是「发一个带 Host 头的 GET，收完 body」。
//! 顺手处理了 chunked 编码，直播流的测试地址经常用它。

use std::io::{Read, Write};
use std::net::TcpStream;

use crate::*;
pub(crate) struct Target {
    host: String,
    port: u16,
    label: String,
}

pub(crate) fn parse_url(url: &str) -> Result<Target, String> {
    let rest = url.trim().trim_end_matches('/');
    let rest = rest.strip_prefix("http://").unwrap_or(rest);
    let (hostpart, _) = match rest.split_once('/') {
        Some((h, p)) => (h, p),
        None => (rest, ""),
    };
    let (host, port) = match hostpart.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>().map_err(|_| format!("端口不合法: {p}"))?,
        ),
        None => (hostpart.to_string(), 80),
    };
    if host.is_empty() {
        return Err("地址里没有主机名".to_string());
    }
    // localhost 在 Windows 上会先解析到 ::1，而核心只监听 127.0.0.1，
    // 那样每次都要等一次连接被拒。直接钉死到 IPv4，探针才够快。
    let host = if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1".to_string()
    } else {
        host
    };
    let label = format!(
        "http://{}:{}",
        if host == "127.0.0.1" {
            "localhost"
        } else {
            &host
        },
        port
    );
    Ok(Target { host, port, label })
}

/// 极简 HTTP/1.1 GET，够用就行：自己发请求、自己拆响应，连 chunked 都顺手处理了
pub(crate) fn http_get(t: &Target, path: &str) -> Result<(u16, String), String> {
    let addr = format!("{}:{}", t.host, t.port);
    let mut stream = TcpStream::connect(&addr).map_err(|e| format!("连不上 {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .ok();
    stream
        .set_write_timeout(Some(std::time::Duration::from_secs(3)))
        .ok();

    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        path, addr
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    stream.flush().ok();

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > 32 * 1024 * 1024 {
                    break;
                }
            }
            Err(e) => {
                if raw.is_empty() {
                    return Err(e.to_string());
                }
                break;
            }
        }
    }

    let split = find_subsequence(&raw, b"\r\n\r\n").ok_or("响应里没有头部结束标记")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut body = raw[split + 4..].to_vec();

    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let mut chunked = false;
    for line in head.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("transfer-encoding:") {
            if v.contains("chunked") {
                chunked = true;
            }
        }
    }
    if chunked {
        body = dechunk(&body);
    }

    Ok((status, String::from_utf8_lossy(&body).to_string()))
}

pub(crate) fn dechunk(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let Some(pos) = find_subsequence(&data[i..], b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&data[i..i + pos]).to_string();
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = match usize::from_str_radix(size_hex, 16) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let start = i + pos + 2;
        if start + size > data.len() {
            out.extend_from_slice(&data[start..]);
            break;
        }
        out.extend_from_slice(&data[start..start + size]);
        i = start + size + 2;
    }
    out
}

pub(crate) fn probe(url: &str) -> Result<(), String> {
    let t = parse_url(url)?;
    let t0 = Instant::now();

    let (vcode, vbody) = http_get(&t, "/api/version")?;
    let ms = t0.elapsed().as_millis();
    if vcode != 200 {
        return Err(format!("{} 返回 HTTP {}（不是录制核心？）", t.label, vcode));
    }
    let ver = serde_json::from_str::<serde_json::Value>(&vbody).unwrap_or(serde_json::Value::Null);
    // C# 那边回的是 GitVersion 的整个对象，Rust 骨架回的是 {version, kind}
    let version_text = ["version", "fullSemVer", "informationalVersion", "semVer"]
        .iter()
        .find_map(|k| ver.get(*k).and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| vbody.trim().trim_matches('"').to_string());
    let kind = ver
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("bililive-recorder (C#)");

    println!("核心      {}", t.label);
    println!("版本      {}  ({})", version_text, kind);
    println!("响应      {} ms", ms);

    if let Ok((_, wd)) = http_get(&t, "/api/misc/workDirectory") {
        // 回的是 JSON 字符串，反序列化一次才能把 \\ 还原成 \
        let wd = serde_json::from_str::<String>(&wd)
            .unwrap_or_else(|_| wd.trim().trim_matches('"').to_string());
        println!("工作目录  {}", wd);
    }

    let (rcode, rbody) = http_get(&t, "/api/room")?;
    if rcode != 200 {
        return Err(format!("/api/room 返回 HTTP {}", rcode));
    }
    let rooms: Vec<serde_json::Value> =
        serde_json::from_str(&rbody).map_err(|e| format!("/api/room 不是数组: {e}"))?;

    println!("房间数    {}", rooms.len());
    if rooms.is_empty() {
        return Ok(());
    }

    println!();
    println!(
        "{} {} {} {} {} {}",
        pad("roomId", 12),
        pad("自动录", 8),
        pad("录制中", 8),
        pad("开播", 6),
        pad("主播", 20),
        "标题"
    );
    println!("{}", "-".repeat(100));
    for r in &rooms {
        let id = r.get("roomId").and_then(|v| v.as_i64()).unwrap_or(0);
        let auto = r
            .get("autoRecord")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let rec = r
            .get("recording")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let live = r
            .get("streaming")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("-");
        let title = r.get("title").and_then(|v| v.as_str()).unwrap_or("");
        println!(
            "{} {} {} {} {} {}",
            pad(&id.to_string(), 12),
            pad(if auto { "是" } else { "否" }, 8),
            pad(if rec { "是" } else { "否" }, 8),
            pad(if live { "是" } else { "否" }, 6),
            pad(&truncate(name, 9), 20),
            truncate(title, 30)
        );
    }

    // 优先看正在录的那个房间，统计字段才有内容
    let sample = rooms
        .iter()
        .find(|r| {
            r.get("recording")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        })
        .or_else(|| rooms.first());
    if let Some(s) = sample.and_then(|r| r.get("recordingStats")) {
        let keys = [
            "sessionDuration",
            "totalInputBytes",
            "currentFileSize",
            "addedDuration",
            "passedTime",
            "durationRatio",
        ];
        let filled: Vec<String> = keys
            .iter()
            .map(|k| {
                format!(
                    "{}={}",
                    k,
                    s.get(*k)
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "缺".into())
                )
            })
            .collect();
        println!();
        println!("录制统计  {}", filled.join("  "));
    }
    Ok(())
}
