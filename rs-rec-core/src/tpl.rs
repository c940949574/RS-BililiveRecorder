//! 文件名模板（Fluid 语法的一个够用子集）
//!
//! 官方核心用 Fluid 引擎，默认模板长这样：
//! ```text
//! {{ roomId }}-{{ name | unescape }}/录制-{{ roomId }}-{{ "now" | time_zone: "Asia/Shanghai" | format_date: "yyyyMMdd-HHmmss-fff" }}-{{ title | unescape }}.flv
//! ```
//!
//! 这里实现的子集足够把这行渲染对：
//! - 变量：`{{ name }}`；未知变量渲染成空串，名字回传给调用方做日志
//! - 字面量：`{{ "now" }}`（渲染时刻）
//! - 过滤器：`truncate: 30`、`default: "未命名"`、`unescape`、`time_zone`（忽略，只有 +8）、
//!   `format_date: "yyyyMMdd-HHmmss-fff"`、`upcase`/`downcase`
//! - 路径安全：`/` 和 `\` 都当分隔符，`..` 直接拒绝，段内非法字符换成 `_`

/// 渲染需要的上下文。时间相关字段都从 `timestamp`（yymmdd-HHmmss）里切。
#[derive(Debug, Clone)]
pub struct Vars {
    pub room_id: i64,
    /// B 站短号：核心没单独取，先用房间号兜底
    pub short_id: i64,
    pub name: String,
    pub title: String,
    pub area_parent: String,
    pub area_child: String,
    /// yymmdd-HHmmss，例如 261207-031500
    pub timestamp: String,
}

impl Vars {
    pub fn new(
        room_id: i64,
        name: &str,
        title: &str,
        area_parent: &str,
        area_child: &str,
        timestamp: &str,
    ) -> Self {
        Self {
            room_id,
            short_id: room_id,
            name: name.to_string(),
            title: title.to_string(),
            area_parent: area_parent.to_string(),
            area_child: area_child.to_string(),
            timestamp: timestamp.to_string(),
        }
    }

    fn slice(&self, r: std::ops::Range<usize>) -> String {
        self.timestamp.get(r).unwrap_or("").to_string()
    }

    /// 变量名 → 值。键名按官方模板的驼峰写法，另收几个别名。
    fn lookup(&self, key: &str) -> Option<String> {
        Some(match key {
            "roomId" | "room_id" => self.room_id.to_string(),
            "shortId" | "short_id" => self.short_id.to_string(),
            "name" | "uname" | "anchor" => self.name.clone(),
            "title" | "liveTitle" => self.title.clone(),
            "areaParent" | "parentArea" => self.area_parent.clone(),
            "areaChild" | "area" => self.area_child.clone(),
            "timestamp" | "sessionTimestamp" => self.timestamp.clone(),
            "year" => format!("20{}", self.slice(0..2)),
            "month" => self.slice(2..4),
            "day" => self.slice(4..6),
            "hour" => self.slice(7..9),
            "minute" => self.slice(9..11),
            "second" => self.slice(11..13),
            _ => return None,
        })
    }
}

/// 变量的两种形态：文本，或者一个时间点（只有 `"now"` 会产生）
enum Val {
    Str(String),
    Time { ms: u64 },
}

impl Val {
    fn into_text(self) -> String {
        match self {
            Val::Str(s) => s,
            // 时间没走 format_date 就直接输出会被当成空，比输出一串怪数字更安全
            Val::Time { .. } => String::new(),
        }
    }
}

/// 渲染结果：文本 + 遇到过的未知变量（去重，调用方决定要不要写日志）
pub struct Rendered {
    pub text: String,
    pub unknown: Vec<String>,
}

pub fn render(tpl: &str, vars: &Vars) -> Result<Rendered, String> {
    let mut out = String::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut rest = tpl;

    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find("}}")
            .ok_or_else(|| "模板里的 {{ 没有闭合，少了一个 }}".to_string())?;
        let expr = after[..end].trim();
        out.push_str(&eval(expr, vars, &mut unknown).into_text());
        rest = &after[end + 2..];
    }
    out.push_str(rest);

    // 单个 {{ 的残留通常是写错了，直接报出来，别默默渲染成怪路径
    if out.contains("{{") || out.contains("}}") {
        return Err("模板里有不成对的 {{ 或 }}".to_string());
    }
    Ok(Rendered { text: out, unknown })
}

fn eval(expr: &str, vars: &Vars, unknown: &mut Vec<String>) -> Val {
    let mut parts = expr.split('|');
    let head = parts.next().unwrap_or("").trim();
    let mut val = match unquote(head) {
        // 字面量：只有 "now" 有意义，其它就是一段固定文本
        Some(lit) => {
            if lit == "now" {
                Val::Time { ms: now_ms() }
            } else {
                Val::Str(lit)
            }
        }
        None => match vars.lookup(head) {
            Some(v) => Val::Str(v),
            None => {
                if !head.is_empty() && !unknown.iter().any(|u| u == head) {
                    unknown.push(head.to_string());
                }
                Val::Str(String::new())
            }
        },
    };
    for f in parts {
        val = apply_filter(val, f.trim());
    }
    val
}

fn apply_filter(v: Val, f: &str) -> Val {
    let (name, arg) = match f.split_once(':') {
        Some((n, a)) => (n.trim(), a.trim()),
        None => (f, ""),
    };
    match name {
        // 官方默认模板里用来还原 `&amp;` 这类实体
        "unescape" => Val::Str(unescape_html(&v.into_text())),
        // 只有 UTC+8，参数忽略
        "time_zone" | "date" => v,
        "format_date" => match v {
            Val::Time { ms } => Val::Str(fmt_date(ms, &unquote_str(arg))),
            other => other,
        },
        "truncate" => {
            let text = v.into_text();
            let n: usize = arg.parse().unwrap_or(0);
            if n > 0 && text.chars().count() > n {
                Val::Str(text.chars().take(n).collect())
            } else {
                Val::Str(text)
            }
        }
        "default" => {
            let text = v.into_text();
            if text.trim().is_empty() {
                Val::Str(unquote_str(arg))
            } else {
                Val::Str(text)
            }
        }
        "upcase" | "upper" => Val::Str(v.into_text().to_uppercase()),
        "downcase" | "lower" => Val::Str(v.into_text().to_lowercase()),
        _ => v,
    }
}

fn unquote(s: &str) -> Option<String> {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        Some(s[1..s.len() - 1].to_string())
    } else {
        None
    }
}

fn unquote_str(s: &str) -> String {
    unquote(s).unwrap_or_else(|| s.trim().to_string())
}

fn unescape_html(s: &str) -> String {
    // &amp; 放最后，避免把 `&amp;lt;` 解成 `<`
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

/// 只认 yyyy/MM/dd/HH/mm/ss/fff 这七个 token，其余字符原样保留
fn fmt_date(ms: u64, fmt: &str) -> String {
    let secs = ms / 1000 + 8 * 3600;
    let millis = ms % 1000;
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(days);

    let mut out = fmt.to_string();
    // 长 token 先替换，且替换出来的都是数字，不会被后面的 pattern 二次命中
    for (pat, val) in [
        ("yyyy", format!("{y:04}")),
        ("fff", format!("{millis:03}")),
        ("MM", format!("{m:02}")),
        ("dd", format!("{d:02}")),
        ("HH", format!("{:02}", rem / 3600)),
        ("mm", format!("{:02}", (rem % 3600) / 60)),
        ("ss", format!("{:02}", rem % 60)),
    ] {
        out = out.replace(pat, &val);
    }
    out
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 官方默认模板的等价写法：房间号-主播名/录制-房间号-时间-标题.flv
///
/// 只当「测试模板」接口的示例；录制时模板为空仍然走旧的固定命名，
/// 免得升级后所有人的目录结构突然变一层。
pub const DEFAULT_TEMPLATE: &str = "{{ roomId }}-{{ name | unescape }}/录制-{{ roomId }}-{{ \"now\" | time_zone: \"Asia/Shanghai\" | format_date: \"yyyyMMdd-HHmmss-fff\" }}-{{ title | unescape }}.flv";

/// 把 Unix 秒（UTC）按 +08:00 格式化成 yymmdd-HHmmss
pub fn stamp_from_unix(secs: u64) -> String {
    let local = secs + 8 * 3600;
    let days = (local / 86400) as i64;
    let rem = local % 86400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:02}{:02}{:02}-{:02}{:02}{:02}",
        (y % 100) as u32,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

pub fn now_stamp() -> String {
    stamp_from_unix(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    )
}

/// Howard Hinnant 的 civil_from_days：日数（1970-01-01 起）→ 年月日
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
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

/// 把渲染结果整理成安全的相对路径段。
///
/// `..` 一律拒绝（防止模板把文件写到工作目录外面）；空段和 `.` 直接丢掉。
pub fn to_segments(rendered: &str) -> Result<Vec<String>, String> {
    if rendered.trim().is_empty() {
        return Err("模板渲染出来是空的".to_string());
    }
    let mut segs = Vec::new();
    for raw in rendered.split(['/', '\\']) {
        let s = raw.trim();
        if s.is_empty() || s == "." {
            continue;
        }
        if s == ".." {
            return Err("模板里不能出现 ..（会写到工作目录外）".to_string());
        }
        segs.push(sanitize_segment(s));
    }
    if segs.is_empty() {
        return Err("模板渲染出来没有有效路径".to_string());
    }
    if segs.len() > 8 {
        return Err(format!("模板目录层数太多（{} 层），最多 8 层", segs.len()));
    }
    Ok(segs)
}

fn sanitize_segment(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars().take(120) {
        let bad = matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') || (c as u32) < 0x20;
        out.push(if bad { '_' } else { c });
    }
    let trimmed = out.trim().trim_end_matches('.').to_string();
    if trimmed.is_empty() {
        "未命名".to_string()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Vars {
        Vars::new(
            4493658,
            "测试主播",
            "测试标题",
            "虚拟主播",
            "日常",
            "261207-031500",
        )
    }

    #[test]
    fn plain_vars() {
        let r = render(
            "{{ name }}_{{ year }}{{ month }}{{ day }}-{{ hour }}{{ minute }}{{ second }}",
            &vars(),
        )
        .unwrap();
        assert_eq!(r.text, "测试主播_20261207-031500");
        assert!(r.unknown.is_empty());
    }

    #[test]
    fn filters() {
        let r = render("{{ title | truncate: 2 }}", &vars()).unwrap();
        assert_eq!(r.text, "测试");
        let r = render("{{ notExist | default: \"未命名\" }}", &vars()).unwrap();
        assert_eq!(r.text, "未命名");
        assert_eq!(r.unknown, vec!["notExist".to_string()]);
    }

    /// 官方默认模板必须能渲染对，否则生产上的目录结构会全变
    #[test]
    fn official_default_template() {
        let r = render(DEFAULT_TEMPLATE, &vars()).unwrap();
        assert!(r.unknown.is_empty(), "不该有未知变量: {:?}", r.unknown);
        let segs = to_segments(&r.text).unwrap();
        assert_eq!(segs.len(), 2, "应该是一层目录 + 一个文件: {segs:?}");
        assert_eq!(segs[0], "4493658-测试主播");
        assert!(segs[1].starts_with("录制-4493658-"), "{}", segs[1]);
        assert!(segs[1].ends_with("-测试标题.flv"), "{}", segs[1]);
        // 文件名形如 录制-房间号-yyyyMMdd-HHmmss-fff-标题.flv
        let parts: Vec<&str> = segs[1].split('-').collect();
        assert!(parts.len() >= 6, "{}", segs[1]);
        assert_eq!(parts[1], "4493658");
        assert_eq!(parts[2].len(), 8, "日期应有 8 位: {parts:?}");
        assert_eq!(parts[3].len(), 6, "时间应有 6 位: {parts:?}");
        assert_eq!(parts[4].len(), 3, "毫秒应有 3 位: {parts:?}");
    }

    #[test]
    fn unescape_entities() {
        let mut v = vars();
        v.title = "A &amp; B &lt;C&gt;".to_string();
        let r = render("{{ title | unescape }}", &v).unwrap();
        assert_eq!(r.text, "A & B <C>");
    }

    #[test]
    fn folders_and_safety() {
        let segs = to_segments("4493658/测试主播/文件.flv").unwrap();
        assert_eq!(segs, vec!["4493658", "测试主播", "文件.flv"]);
        assert!(to_segments("../逃出去").is_err());
        assert_eq!(to_segments("a//b").unwrap().len(), 2);
        assert_eq!(to_segments("a:b\\c").unwrap(), vec!["a_b", "c"]);
    }

    #[test]
    fn unclosed_braces() {
        assert!(render("{{ name ", &vars()).is_err());
        assert!(render("{{ name }", &vars()).is_err());
    }
}
