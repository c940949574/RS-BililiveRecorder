//! 时间戳、日期换算和数字格式化的小工具。

/// 备份文件名用的时间戳，形如 20261130-183045
pub fn chrono_like_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 把「1970-01-01 起的天数」换成公历年月日（UTC）
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub const DEFAULT_PORT: u16 = 2356;

/// 当前 Unix 时间（秒，带小数）
pub fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 折线图 X 轴刻度：Unix 秒 -> 本地时分秒
pub fn clock_label(secs: f64) -> String {
    let t = secs as i64 + 8 * 3600; // 固定 UTC+8
    format!("{:02}:{:02}:{:02}", (t / 3600) % 24, (t / 60) % 60, t % 60)
}

/// 有限数值保留 n 位小数；NaN / Infinity 显示为 "—"
pub fn fmt_finite(x: f64, digits: usize) -> String {
    if x.is_finite() {
        format!("{x:.digits$}")
    } else {
        "—".to_string()
    }
}

/// 日志时间只显示时分秒（核心给的是完整 ISO 时间）
pub fn short_time(ts: &str) -> String {
    if ts.is_empty() {
        return String::new();
    }
    let part = ts
        .split('T')
        .nth(1)
        .or_else(|| ts.split(' ').nth(1))
        .unwrap_or(ts);
    part.chars().take(8).collect()
}
