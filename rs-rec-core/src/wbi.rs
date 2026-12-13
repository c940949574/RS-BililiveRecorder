//! B 站直播弹幕的 wbi 签名 + `getDanmuInfo`。
//!
//! 老接口 `room/v1/Danmu/getConf` 虽然还能用，但拿到的匿名 token 只配匿名认证，
//! 实测只能收到进场/榜单这类公共事件，`DANMU_MSG` 一条都不推。要拿真弹幕，必须
//! 和官方网页一致：nav 取 wbi key → 签名请求 `getDanmuInfo` → 登录 uid + buvid3 认证。
//!
//! 签名规则（与 C# 核心 `Wbi.cs` 一致）：
//! 参数值去掉 `!'()*` → 加 `wts` → 按 key 字典序 → form 编码拼成 `k=v&...`
//! → 末尾拼 32 位 mixin key → MD5 小写十六进制，作为 `w_rid`。

use reqwest::blocking::Client;

/// 从 img/sub 拼出 mixin key 的固定混排表（B 站前端写死的那张）
const KEY_MAP: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

pub struct DanmuServer {
    pub token: String,
    pub host: String,
    pub port: u16,
}

/// `img_key`（32 位）+ `sub_key`（32 位）→ 32 位 mixin key
pub fn mixin_key(img: &str, sub: &str) -> Option<String> {
    let full: Vec<char> = format!("{img}{sub}").chars().collect();
    if full.len() < 64 {
        return None;
    }
    Some((0..32).map(|i| full[KEY_MAP[i]]).collect())
}

/// .NET `FormUrlEncodedContent` 的等价编码：字母数字和 `-_.` 原样，空格变 `+`，其余百分号编码
fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 算出 `w_rid`。`ts` 单独传是为了能在测试里用固定时间对拍。
pub fn sign(params: &[(&str, &str)], mixin: &str, ts: u64) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| {
            (
                (*k).to_string(),
                v.chars()
                    .filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*'))
                    .collect(),
            )
        })
        .collect();
    pairs.push(("wts".to_string(), ts.to_string()));
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let body = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    crate::md5::hex(&crate::md5::digest(format!("{body}{mixin}").as_bytes()))
}

fn file_stem(url: &str) -> Option<String> {
    let name = url.rsplit('/').next()?;
    let stem = name.split('.').next()?;
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_string())
    }
}

/// 向 nav 要一次 wbi key。登录态下 `code=0`；未登录也可能带 key，所以不硬卡 code。
pub fn wbi_key(client: &Client, cookie: &str, ua: &str) -> Result<String, String> {
    let resp = client
        .get("https://api.bilibili.com/x/web-interface/nav")
        .header("User-Agent", ua)
        .header("Referer", "https://www.bilibili.com/")
        .header("Cookie", cookie)
        .send()
        .map_err(|e| format!("请求 nav 失败: {e}"))?;
    let text = resp.text().map_err(|e| format!("读 nav 响应失败: {e}"))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("nav 返回的不是 JSON: {e}"))?;
    let img = v["data"]["wbi_img"]["img_url"]
        .as_str()
        .and_then(file_stem)
        .ok_or("nav 里没有 wbi_img.img_url")?;
    let sub = v["data"]["wbi_img"]["sub_url"]
        .as_str()
        .and_then(file_stem)
        .ok_or("nav 里没有 wbi_img.sub_url")?;
    mixin_key(&img, &sub).ok_or_else(|| "wbi key 拼不出来（img/sub 长度不够）".to_string())
}

/// 签名请求 `getDanmuInfo`，只返回 `data` 对象。
/// token 和 host_list 都在里面，具体挑哪个端口交给调用方（那边已有按
/// Tcp/Ws/Wss 选端口的逻辑，这里再写一遍只会多一处要维护的规则）。
pub fn fetch_danmu_data(
    client: &Client,
    api_host: &str,
    room_id: i64,
    cookie: &str,
    ua: &str,
) -> Result<serde_json::Value, String> {
    let mixin = wbi_key(client, cookie, ua)?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let id = room_id.to_string();
    let params = [
        ("id", id.as_str()),
        ("type", "0"),
        ("web_location", "444.8"),
    ];
    let w_rid = sign(&params, &mixin, ts);
    let url = format!(
        "{api_host}/xlive/web-room/v1/index/getDanmuInfo?id={room_id}&type=0&web_location=444.8&w_rid={w_rid}&wts={ts}"
    );
    let resp = client
        .get(&url)
        .header("User-Agent", ua)
        .header("Referer", format!("https://live.bilibili.com/{room_id}"))
        .header("Cookie", cookie)
        .send()
        .map_err(|e| format!("请求 getDanmuInfo 失败: {e}"))?;
    let text = resp
        .text()
        .map_err(|e| format!("读 getDanmuInfo 响应失败: {e}"))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("getDanmuInfo 不是 JSON: {e}"))?;
    let code = v["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        return Err(format!(
            "getDanmuInfo code={code} message={}",
            v["message"].as_str().unwrap_or("")
        ));
    }
    v.get("data")
        .cloned()
        .ok_or_else(|| "getDanmuInfo 没有 data".to_string())
}

/// 签名请求 `getDanmuInfo`，拿 token 与第一台服务器的 wss 地址。
pub fn fetch_danmu_info(
    client: &Client,
    api_host: &str,
    room_id: i64,
    cookie: &str,
    ua: &str,
) -> Result<DanmuServer, String> {
    let data = fetch_danmu_data(client, api_host, room_id, cookie, ua)?;
    let token = data["token"].as_str().unwrap_or("").to_string();
    let first = data["host_list"]
        .as_array()
        .and_then(|a| a.first())
        .ok_or("getDanmuInfo 没有 host_list")?;
    let host = first["host"].as_str().unwrap_or("").to_string();
    let port = first["wss_port"].as_u64().unwrap_or(443) as u16;
    if token.is_empty() || host.is_empty() {
        return Err("getDanmuInfo 返回的 token 或 host 是空的".to_string());
    }
    Ok(DanmuServer { token, host, port })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用 C# 流程在 DYS 直播间跑出来的真实签名对拍：
    /// img=7cd084941338484aae1ad9425b84077c sub=4932caff0ff746eab6f01bf08b70ac45
    /// id=545068 type=0 web_location=444.8 wts=1796659834 → w_rid 如下
    #[test]
    fn sign_matches_real_bilibili_request() {
        let key = mixin_key(
            "7cd084941338484aae1ad9425b84077c",
            "4932caff0ff746eab6f01bf08b70ac45",
        )
        .unwrap();
        let rid = sign(
            &[("id", "545068"), ("type", "0"), ("web_location", "444.8")],
            &key,
            1796659834,
        );
        assert_eq!(rid, "061df1ccfe0d7da3b40d20214adb7801");
    }

    #[test]
    fn mixin_key_rejects_short_input() {
        assert!(mixin_key("abc", "def").is_none());
    }

    #[test]
    fn form_encode_matches_dotnet() {
        assert_eq!(form_encode("a b"), "a+b");
        assert_eq!(form_encode("444.8"), "444.8");
        assert_eq!(form_encode("a&b"), "a%26b");
    }
}
