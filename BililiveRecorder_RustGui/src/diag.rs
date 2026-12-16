//! 一键诊断：顶栏点「诊断」→ 把排障要问的每件事写成 `data\diag-<时间>.txt`。
//!
//! 排查「为什么这台机器上不能播」时对方只要点一下按钮、把文件发回来就行，
//! 不用再来回问「有没有 ffmpeg / 显卡是什么 / 解码器在不在 / 房间在不在录」。

use crate::App;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn env_of(k: &str) -> String {
    match std::env::var(k) {
        Ok(v) if !v.is_empty() => v,
        _ => "(未设置)".to_string(),
    }
}

fn human_size(n: u64) -> String {
    if n >= 1 << 30 {
        format!("{:.2} GB", n as f64 / (1u64 << 30) as f64)
    } else if n >= 1 << 20 {
        format!("{:.1} MB", n as f64 / (1u64 << 20) as f64)
    } else if n >= 1 << 10 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

/// 读文件末尾若干行（日志很长，只带最后一点就够看）
fn tail(path: &Path, lines: usize) -> String {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let v: Vec<&str> = s.lines().collect();
            let start = v.len().saturating_sub(lines);
            v[start..].join("\n")
        }
        Err(e) => format!("（读不到 {}：{e}）", path.display()),
    }
}

/// epoch 秒 →（可读 UTC 时间, 文件名用的时间戳）
fn fmt_utc(secs: u64) -> (String, String) {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // civil_from_days（Howard Hinnant 的算法，不引 chrono）
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    (
        format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02} UTC"),
        format!("{y:04}{m:02}{d:02}-{h:02}{mi:02}{s:02}"),
    )
}

fn os_info() -> String {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_LOCAL_MACHINE;
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        if let Ok(k) = hklm.open_subkey("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion") {
            let product: String = k.get_value("ProductName").unwrap_or_default();
            let build: String = k.get_value("CurrentBuild").unwrap_or_default();
            let disp: String = k.get_value("DisplayVersion").unwrap_or_default();
            let edition: String = k.get_value("EditionID").unwrap_or_default();
            if !product.is_empty() {
                return format!("{product} {disp}（build {build}，{edition}）");
            }
        }
        "读取注册表失败".to_string()
    }
    #[cfg(not(windows))]
    {
        format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
    }
}

/// 生成诊断报告，写到 `data\diag-<时间>.txt`，返回文件路径。
pub(crate) fn write_report(app: &App) -> Result<PathBuf, String> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (readable, stamp) = fmt_utc(secs);
    let text = build(app, &readable);
    let dir = app.data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}：{e}", dir.display()))?;
    let path = dir.join(format!("diag-{stamp}.txt"));
    std::fs::write(&path, text).map_err(|e| format!("{}：{e}", path.display()))?;
    Ok(path)
}

fn build(app: &App, stamp: &str) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "RS 录播姬 诊断报告");
    let _ = writeln!(s, "生成时间：{stamp}");
    let _ = writeln!(s, "GUI 版本：{}", env!("CARGO_PKG_VERSION"));
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "(取不到)".into());
    let _ = writeln!(s, "程序路径：{exe}");
    let _ = writeln!(s, "程序目录：{}", app.exe_dir.display());

    // ---- 程序目录清单：看名字和大小就能知道核心在不在、是不是解压出来的 ----
    let _ = writeln!(s, "\n== 程序目录里的文件 ==");
    match std::fs::read_dir(&app.exe_dir) {
        Ok(rd) => {
            let mut items: Vec<(String, u64, bool)> = rd
                .flatten()
                .filter_map(|e| {
                    let m = e.metadata().ok()?;
                    Some((
                        e.file_name().to_string_lossy().to_string(),
                        m.len(),
                        m.is_dir(),
                    ))
                })
                .collect();
            items.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
            let total = items.len();
            for (i, (name, len, is_dir)) in items.into_iter().enumerate() {
                if i >= 60 {
                    let _ = writeln!(s, "  …… 还有 {} 项没列", total - 60);
                    break;
                }
                if is_dir {
                    let _ = writeln!(s, "  {name}\\");
                } else {
                    let _ = writeln!(s, "  {name}  ({})", human_size(len));
                }
            }
        }
        Err(e) => {
            let _ = writeln!(s, "  （读不到目录：{e}）");
        }
    }

    // ---- 录制核心 ----
    let _ = writeln!(s, "\n== 录制核心 ==");
    let _ = writeln!(s, "界面看到的核心状态：{}", app.launcher.state_text());
    let _ = writeln!(s, "核心地址：{}", app.cfg.base_url);
    match app.client.get_json("/api/version") {
        Ok(v) => {
            let kind = v.get("kind").and_then(|x| x.as_str()).unwrap_or("?");
            let ver = v
                .get("informationalVersion")
                .or_else(|| v.get("fullSemVer"))
                .and_then(|x| x.as_str())
                .unwrap_or("?");
            let _ = writeln!(s, "核心 /api/version：kind={kind} version={ver}");
        }
        Err(e) => {
            let _ = writeln!(s, "核心 /api/version：请求失败（{e}）");
        }
    }
    let _ = writeln!(
        s,
        "核心报告的工作目录：{}",
        app.api_workdir.as_deref().unwrap_or("（未取到）")
    );
    let _ = writeln!(s, "界面兜底的工作目录：{}", app.work_dir().display());
    let _ = writeln!(
        s,
        "房间数：{}（录制中 {}）",
        app.rooms.len(),
        app.rooms.iter().filter(|r| r.recording).count()
    );

    // ---- 系统 ----
    let _ = writeln!(s, "\n== 系统 ==");
    let _ = writeln!(s, "操作系统：{}", os_info());
    let _ = writeln!(
        s,
        "架构：{}　处理器：{}　逻辑核心数：{}",
        env_of("PROCESSOR_ARCHITECTURE"),
        env_of("PROCESSOR_IDENTIFIER"),
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0)
    );

    // ---- 显卡 / 上屏 ----
    let _ = writeln!(s, "\n== 显卡 / 上屏 ==");
    let _ = writeln!(s, "首选显卡设置（playerGpu）：{}", app.cfg.player_gpu);
    #[cfg(windows)]
    {
        let devs = crate::media::adapter_list();
        if devs.is_empty() {
            let _ = writeln!(s, "DXGI 适配器：一个也没枚举到");
        } else {
            for d in devs {
                let _ = writeln!(s, "DXGI 适配器：{d}");
            }
        }
        let rn = crate::gpu_view::renderer_name();
        let _ = writeln!(
            s,
            "界面 GL 实际所在显卡：{}",
            if rn.is_empty() {
                "（还没绘制过）"
            } else {
                &rn
            }
        );
        let _ = writeln!(
            s,
            "WGL_NV_DX_interop 可用：{}",
            if crate::gpu_view::supported() {
                "是"
            } else {
                "否（硬解零拷贝不可用，只能软解）"
            }
        );
        let _ = writeln!(
            s,
            "能拿到 D3D11 设备：{}",
            if crate::gpu_view::auto_device().is_some() {
                "是"
            } else {
                "否"
            }
        );
    }
    #[cfg(not(windows))]
    {
        let _ = writeln!(s, "非 Windows：无硬解 / 零拷贝上屏");
    }

    // ---- 播放器 / 解码 ----
    let _ = writeln!(s, "\n== 播放器 / 解码 ==");
    let _ = writeln!(s, "解码方式设置（playerDecode）：{}", app.cfg.player_decode);
    let _ = writeln!(s, "低延迟解码设置：{}", app.cfg.player_low_latency);
    let _ = writeln!(
        s,
        "设置里填的播放器路径（playerPath）：{}",
        if app.cfg.player_path.trim().is_empty() {
            "（空）"
        } else {
            app.cfg.player_path.as_str()
        }
    );
    #[cfg(windows)]
    {
        use crate::media::{MediaCodec, has_decoder};
        for (name, c) in [
            ("H.264", MediaCodec::Avc),
            ("HEVC", MediaCodec::Hevc),
            ("AV1", MediaCodec::Av1),
        ] {
            let _ = writeln!(
                s,
                "Media Foundation {name} 解码器：{}",
                if has_decoder(c) { "在位" } else { "缺失" }
            );
        }
    }
    let _ = writeln!(
        s,
        "纯 Rust 软解（rusty_h264 / rusty_h265 / rusty_av1d）：内置在程序里，恒可用"
    );
    match crate::player::find_ffmpeg(&app.exe_dir, &app.cfg.player_path) {
        Some(p) => {
            let _ = writeln!(s, "ffmpeg：找到了 → {}", p.display());
        }
        None => {
            let _ = writeln!(s, "ffmpeg：没找到（只会走纯 Rust 解码，不依赖 ffmpeg）");
        }
    }
    let _ = writeln!(
        s,
        "排障环境变量：RS_NO_FFMPEG={}　RS_PLAYER={}　RS_AUDIO={}　RS_GPU_DEBUG={}",
        env_of("RS_NO_FFMPEG"),
        env_of("RS_PLAYER"),
        env_of("RS_AUDIO"),
        env_of("RS_GPU_DEBUG"),
    );

    // ---- 声音输出 ----
    let _ = writeln!(s, "\n== 声音输出 ==");
    {
        use cpal::traits::{DeviceTrait, HostTrait};
        let host = cpal::default_host();
        match host.default_output_device() {
            Some(d) => {
                let _ = writeln!(s, "默认输出设备：{d}");
                match d.default_output_config() {
                    Ok(c) => {
                        let _ = writeln!(s, "默认输出配置：{c:?}");
                    }
                    Err(e) => {
                        let _ = writeln!(s, "默认输出配置读取失败：{e}");
                    }
                }
            }
            None => {
                let _ = writeln!(s, "没有默认声音输出设备（播放将无声）");
            }
        }
    }

    // ---- 房间与找到的录像文件 ----
    let _ = writeln!(s, "\n== 房间 ==");
    if app.rooms.is_empty() {
        let _ = writeln!(s, "（没有房间）");
    }
    for r in &app.rooms {
        let file = match app.find_recording_file(r) {
            Some(p) => {
                let meta = std::fs::metadata(&p).ok();
                let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let age = meta
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(u64::MAX);
                format!("{}（{}，{} 秒前有改动）", p.display(), human_size(len), age)
            }
            None => "（没找到录像文件）".to_string(),
        };
        let _ = writeln!(
            s,
            "  {} [房间 {}] 录制中={} 直播中={} 播放按钮={} 文件={}",
            r.display_name(),
            r.room_id,
            r.recording,
            r.streaming,
            if r.recording {
                "可点"
            } else {
                "灰（只有录制中才可点）"
            },
            file
        );
    }

    // ---- 日志尾部 ----
    let _ = writeln!(s, "\n== gui.log 末尾 25 行 ==");
    let _ = writeln!(s, "{}", tail(&app.gui_log_file(), 25));
    let _ = writeln!(s, "\n== cli.log 末尾 25 行 ==");
    let _ = writeln!(s, "{}", tail(&app.cli_log_file(), 25));

    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_zero_and_known() {
        assert_eq!(
            fmt_utc(0),
            ("1970-01-01 00:00:00 UTC".into(), "19700101-000000".into())
        );
        // 2000-01-01 00:00:00 UTC = 946684800（公历已知）
        assert_eq!(fmt_utc(946_684_800).0, "2000-01-01 00:00:00 UTC");
        // 闰日：2024-02-29 12:00:00 UTC
        assert_eq!(fmt_utc(1_709_208_000).0, "2024-02-29 12:00:00 UTC");
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
    }
}
