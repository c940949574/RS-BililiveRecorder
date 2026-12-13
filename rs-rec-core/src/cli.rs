//! 命令行子命令：不启服务、单独验证某个环节用。
//!
//! `bili` 查房间真实号、`danmaku` 连弹幕服务器、`hls` / `pull` 拉流测试。
//! 这些是「工具箱」后续 AutoFix / Analyze 子命令的落点。

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::*;
/// 按终端显示宽度补齐（中文算 2 格），否则表格会歪
pub(crate) fn pad(s: &str, width: usize) -> String {
    let w: usize = s.chars().map(display_width).sum();
    let mut out = s.to_string();
    for _ in w..width {
        out.push(' ');
    }
    out
}

pub(crate) fn display_width(c: char) -> usize {
    if (c as u32) >= 0x2E80 {
        2
    } else {
        1
    }
}

pub(crate) fn truncate(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        format!("{}…", chars[..max_chars].iter().collect::<String>())
    }
}

// ---------------------------------------------------------------------------
// 命令行：bili / pull
// ---------------------------------------------------------------------------

pub(crate) fn cli_bili(ids: &[i64]) {
    let c = bili::client();
    match bili::room_base_info(&c, ids) {
        Ok(rooms) => {
            for r in rooms {
                println!("房间 {}  {} · {}", r.room_id, r.uname, r.title);
                println!(
                    "  状态    {}{}",
                    if r.live_status == 1 {
                        "直播中"
                    } else {
                        "未开播"
                    },
                    if r.live_time.is_empty() {
                        String::new()
                    } else {
                        format!("  开播于 {}", r.live_time)
                    }
                );
                println!("  分区    {}/{}", r.parent_area_name, r.area_name);
                println!("  主播uid {}", r.uid);
            }
        }
        Err(e) => {
            eprintln!("查房间信息失败: {}", e);
            std::process::exit(1);
        }
    }
    println!();
    for id in ids {
        match bili::play_url(&c, *id) {
            Ok(Some(p)) => println!(
                "房间 {}  流  {}/{}  qn={}  线路 {}",
                id,
                p.format,
                p.codec,
                p.qn,
                p.host
                    .trim_start_matches("https://")
                    .split('/')
                    .next()
                    .unwrap_or("")
            ),
            Ok(None) => println!("房间 {}  没开播，没有流", id),
            Err(e) => println!("房间 {}  取流地址失败: {}", id, e),
        }
    }
}

/// 弹幕探针：连上房间的弹幕服务器，可选把弹幕写成 XML。
/// 不写配置、不碰录制进程，纯诊断 / 验证。
pub(crate) fn cli_danmaku(room: i64, secs: f64, out: Option<PathBuf>) {
    let c = bili::client();
    // cookie 走环境变量：探针要能验证登录态下的真实昵称/uid，
    // 又不该把凭据塞进命令行参数（会进历史记录）。
    let cookie = std::env::var("RS_DANMAKU_COOKIE").unwrap_or_default();
    if cookie.trim().is_empty() {
        println!("提示: 未设置 RS_DANMAKU_COOKIE，昵称会打码、uid 为 0");
    } else {
        println!("已带 cookie 连接（{} 字符）", cookie.trim().chars().count());
    }
    println!("房间 {room} 取弹幕服务器...");
    let mut conn = match danmaku::DanmakuConn::connect_with_cookie(
        &c,
        danmaku::DEFAULT_API_HOST,
        room,
        "",
        bili::UA,
        &cookie,
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("连接失败: {e}");
            std::process::exit(1);
        }
    };
    println!("已连上 {}:{}", conn.ws_host(), conn.ws_port());

    // 房间信息只用于 XML 头部，拿不到也不影响收弹幕
    let base = bili::room_base_info(&c, &[room])
        .ok()
        .and_then(|v| v.into_iter().next());
    let mut writer = match &out {
        Some(p) => {
            let meta = dmlog::RoomMeta {
                room_id: room,
                short_id: base.as_ref().map(|b| b.room_id).unwrap_or(room),
                name: base.as_ref().map(|b| b.uname.clone()).unwrap_or_default(),
                title: base.as_ref().map(|b| b.title.clone()).unwrap_or_default(),
                area_parent: base
                    .as_ref()
                    .map(|b| b.parent_area_name.clone())
                    .unwrap_or_default(),
                area_child: base
                    .as_ref()
                    .map(|b| b.area_name.clone())
                    .unwrap_or_default(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            };
            match dmlog::DmWriter::create(p, &meta, dmlog::WriteOpts::default()) {
                Ok(w) => {
                    println!("弹幕写入 {}", p.display());
                    Some(w)
                }
                Err(e) => {
                    eprintln!("创建弹幕文件失败: {e}");
                    None
                }
            }
        }
        None => None,
    };

    println!("开始收 {} 秒...", secs);
    let deadline = Instant::now() + Duration::from_secs_f64(secs.max(1.0));
    let mut counts: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    let mut samples: Vec<String> = Vec::new();
    let mut gift_samples: Vec<String> = Vec::new();

    while Instant::now() < deadline {
        let mut cmds: Vec<String> = Vec::new();
        let mut sample_out: Vec<String> = Vec::new();
        let mut gift_out: Vec<String> = Vec::new();
        let r = conn.pump(Duration::from_millis(500), &mut |json: &str| {
            if let Some(w) = writer.as_mut() {
                w.on_json(json);
            }
            let v = serde_json::from_str::<serde_json::Value>(json).ok();
            let raw_cmd = v
                .as_ref()
                .and_then(|v| v.get("cmd").and_then(|x| x.as_str()))
                .unwrap_or("?")
                .to_string();
            let cmd = raw_cmd
                .split(':')
                .next()
                .unwrap_or(raw_cmd.as_str())
                .to_string();
            if samples.len() + sample_out.len() < 3 && cmd == "DANMU_MSG" {
                // 聊天类消息完整打出来：uid 来源字段要能看清原始结构
                sample_out.push(json.to_string());
            }
            // 礼物/上舰类：这些是 protobuf（base64），要拿到原文才能逆推字段号
            let giftish = raw_cmd.contains("GIFT")
                || raw_cmd.contains("GUARD")
                || raw_cmd.contains("SUPER_CHAT");
            if giftish && gift_samples.len() + gift_out.len() < 6 {
                gift_out.push(json.to_string());
            }
            cmds.push(cmd);
        });
        samples.extend(sample_out);
        gift_samples.extend(gift_out);
        if let Err(e) = r {
            eprintln!("收包中断: {e}");
            break;
        }
        for cmd in cmds {
            *counts.entry(cmd).or_insert(0) += 1;
        }
    }

    let s = conn.stats.clone();
    conn.close();

    println!(
        "收到消息 {} 条 / 压缩包 {} 个失败 / 收字节 {} / 心跳 {} 次",
        s.msgs, s.broken, s.bytes, s.pings
    );
    if !counts.is_empty() {
        println!("消息类型分布：");
        for (k, v) in &counts {
            println!("  {:<38} {}", k, v);
        }
    }
    if let Some(w) = writer.as_mut() {
        w.finish();
        println!(
            "弹幕落盘：弹幕 {} 条 / SC {} 条 / 礼物 {} 条 / 上船 {} 条",
            w.count_dm, w.count_sc, w.count_gift, w.count_guard
        );
    }
    for (i, x) in samples.iter().enumerate() {
        println!("  样例{}: {}", i + 1, x);
    }
    for (i, x) in gift_samples.iter().enumerate() {
        println!("  礼物样例{}: {}", i + 1, x);
    }
}

pub(crate) fn cli_hls(url: &str, secs: f64, out: PathBuf) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let c = bili::client();
    let lim = crate::session::Limits::default();
    println!("直接跑 HLS 引擎：{} 秒 → {}", secs, out.display());
    let stop = Arc::new(AtomicBool::new(false));
    // CLI 探针没有切片按钮，给个恒不置位的开关占位
    let no_split = AtomicBool::new(false);
    {
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs_f64(secs.max(0.5)));
            s.store(true, Ordering::Relaxed);
        });
    }
    let base = out.clone();
    let mut idx = 0u32;
    let t0 = Instant::now();
    let res = crate::hls::record_hls(
        &c,
        url,
        lim,
        &stop,
        &no_split,
        false,
        || String::new(),
        || {
            idx += 1;
            if idx == 1 {
                base.clone()
            } else {
                base.with_extension(format!("part{}.mp4", idx))
            }
        },
        |_seg, total| {
            print!("\r已写 {:.1} MB", total as f64 / 1_048_576.0);
            let _ = std::io::stdout().flush();
        },
        |_s: &crate::session::SegmentInfo| {},
    );
    match res {
        Ok(o) => println!(
            "\n完成 {:.1} MB / {} 段 / {:?} / 墙钟 {:.1}s",
            o.total_bytes as f64 / 1_048_576.0,
            o.segments.len(),
            o.reason,
            t0.elapsed().as_secs_f64()
        ),
        Err(e) => eprintln!("\n失败: {}", e),
    }
}

pub(crate) fn cli_pull(room: i64, secs: f64, out: PathBuf) {
    let c = bili::client();
    println!("房间 {} 取流地址...", room);
    let p = match bili::play_url(&c, room) {
        Ok(Some(p)) => p,
        Ok(None) => {
            println!("没开播，放弃");
            return;
        }
        Err(e) => {
            eprintln!("取流地址失败: {}", e);
            std::process::exit(1);
        }
    };
    println!(
        "qn={} {}/{}  线路 {}  协议 {}",
        p.qn, p.format, p.codec, p.host, p.protocol
    );

    // HLS 输出是 fMP4，默认文件名换成 .mp4，免得播放器按扩展名误判
    let out = if p.protocol == "http_hls" && out.extension().map(|e| e == "flv").unwrap_or(false) {
        out.with_extension("mp4")
    } else {
        out
    };

    let t0 = Instant::now();
    let mut last_report = Instant::now();
    let mut report = |total: u64| {
        if last_report.elapsed().as_secs() >= 1 {
            last_report = Instant::now();
            let mb = total as f64 / 1_048_576.0;
            print!(
                "\r  {:.2} MB  {:.2} MB/s   ",
                mb,
                mb / t0.elapsed().as_secs_f64()
            );
            let _ = std::io::stdout().flush();
        }
    };

    let res: Result<(u64, bili::StopReason), String> = if p.protocol == "http_hls" {
        println!("走 HLS 引擎（m3u8 + fMP4 分片拼接，不做转码）");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let no_split = std::sync::atomic::AtomicBool::new(false);
        {
            let s = stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs_f64(secs.max(0.5)));
                s.store(true, std::sync::atomic::Ordering::Relaxed);
            });
        }
        let base = out.clone();
        let mut idx = 0u32;
        crate::hls::record_hls(
            &c,
            &p.url,
            crate::session::Limits::default(),
            &stop,
            &no_split,
            false,
            || String::new(),
            || {
                idx += 1;
                if idx == 1 {
                    base.clone()
                } else {
                    base.with_extension(format!("part{}.mp4", idx))
                }
            },
            |_seg, total| report(total),
            |_s: &crate::session::SegmentInfo| {},
        )
        .map(|o| (o.total_bytes, o.reason))
    } else {
        let never = std::sync::atomic::AtomicBool::new(false);
        bili::download_to_file(&c, &p.url, &out, Some(secs), &never, |total| report(total))
            .map(|(total, reason)| (total, reason))
    };
    println!();
    match res {
        Ok((total, _reason)) => {
            let el = t0.elapsed().as_secs_f64();
            println!(
                "写入 {} MB，用时 {:.1}s，平均 {:.2} MB/s",
                total as f64 / 1_048_576.0,
                el,
                (total as f64 / 1_048_576.0) / el.max(0.001)
            );
            println!("文件 {}", out.display());
        }
        Err(e) => {
            eprintln!("拉流失败: {}", e);
            std::process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// 命令行：autofix
// ---------------------------------------------------------------------------

fn human_size(n: u64) -> String {
    const K: f64 = 1024.0;
    let v = n as f64;
    if v < K * K {
        format!("{:.1} KB", v / K)
    } else if v < K * K * K {
        format!("{:.1} MB", v / (K * K))
    } else {
        format!("{:.2} GB", v / (K * K * K))
    }
}

/// 离线修复一个 FLV：`rs-rec-core.exe autofix <input.flv> [output.flv]`
///
/// 默认输出到同目录的 `<原名>.fixed.flv`，绝不覆盖输入。
pub(crate) fn cli_autofix(input: PathBuf, output: Option<PathBuf>) {
    if !input.is_file() {
        eprintln!("找不到输入文件: {}", input.display());
        std::process::exit(2);
    }
    let out = output.unwrap_or_else(|| {
        let stem = input
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "output".to_string());
        input.with_file_name(format!("{stem}.fixed.flv"))
    });

    println!("修复  {}", input.display());
    match autofix::fix_file(&input, &out) {
        Ok(r) => {
            println!("  输入    {}  {} 个 tag", human_size(r.bytes_in), r.tags_in);
            println!(
                "  输出    {} 段 · {} 字节 · {} 个 tag",
                r.segments.len(),
                r.bytes_out,
                r.tags_out
            );
            for (i, s) in r.segments.iter().enumerate() {
                let name = std::path::Path::new(&s.file)
                    .file_name()
                    .map(|x| x.to_string_lossy().to_string())
                    .unwrap_or_else(|| s.file.clone());
                println!(
                    "    第{}段  {}  {} 个 tag · {:.1} 秒 · {}",
                    i + 1,
                    name,
                    s.tags_out,
                    s.duration_ms as f64 / 1000.0,
                    match s.metadata {
                        autofix::MetaOutcome::Rewritten => "已重算元数据",
                        autofix::MetaOutcome::Kept => "元数据原样保留",
                        autofix::MetaOutcome::Created => "新建元数据",
                    }
                );
            }
            println!(
                "  丢弃    重复包 {} · 重复序列头 {} · 旧 script {}",
                r.duplicate_chunks,
                r.duplicate_headers,
                r.segments
                    .iter()
                    .map(|s| s.scripts_dropped)
                    .sum::<u64>()
                    .saturating_sub(r.segments.len() as u64)
            );
            println!(
                "  时间戳  修正跳变 {} 次 · 总时长 {:.1} 秒",
                r.timestamp_jumps,
                r.duration_ms as f64 / 1000.0
            );
            if r.resyncs > 0 {
                println!(
                    "  损坏    跳过 {} 字节垃圾（重同步 {} 次）",
                    r.skipped_bytes, r.resyncs
                );
            }
        }
        Err(e) => {
            eprintln!("修复失败: {e}");
            std::process::exit(1);
        }
    }
}

/// 只分析不修复：`analyze <input.flv> [--json] [--json-indented]`
///
/// 与 `autofix` 走同一套判定（见 `autofix::analyze_file`），
/// 区别只是不写任何文件、把结论打成报告。
pub(crate) fn cli_analyze(input: PathBuf, json: bool, indent: bool) {
    if !input.is_file() {
        eprintln!("找不到输入文件: {}", input.display());
        std::process::exit(2);
    }
    match autofix::analyze_file(&input) {
        Ok(r) => {
            if json || indent {
                let v = r.to_json();
                let s = if indent {
                    serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
                } else {
                    v.to_string()
                };
                println!("{s}");
            } else {
                print!("{}", r.summary());
            }
        }
        Err(e) => {
            eprintln!("分析失败: {e}");
            std::process::exit(1);
        }
    }
}
