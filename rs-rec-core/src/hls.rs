//! B 站 HLS(fMP4) 直播录制。
//!
//! 结构（实测 9744644）：
//! - m3u8 是 1 秒一片的滑动窗口，`EXT-X-MAP` 给一个 init（`ftyp`+`moov`，约 1.2KB）
//! - 每个媒体分片是 `moof`+`mdat` 交替，**不带 moov**，`tfdt` 跨片连续递增
//! - `EXT-BILI-AUX:xxx|K|...` 表示这个分片从关键帧开始，`N` 表示不是
//!
//! 所以「init + 连续分片原样拼」就是合法 fMP4，不需要转码。
//! 每段开头重写一遍 init，并把该段所有 `tfdt` 减去段起点的值，
//! 这样每段时长都从 0 算起，跟 FLV 引擎的行为一致。

use crate::bili::StopReason;
use crate::session::{Limits, SegmentInfo, SessionOut};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// m3u8 拉取失败重试次数
const M3U8_RETRIES: usize = 3;
/// 单个分片下载重试次数
const SEG_RETRIES: usize = 3;

#[derive(Debug, Clone)]
pub(crate) struct MediaSeg {
    seq: u64,
    uri: String,
    key: bool,
    duration: f64,
}

#[derive(Debug, Clone)]
pub(crate) struct Playlist {
    map: Option<String>,
    target: f64,
    segs: Vec<MediaSeg>,
}

/// 解析 media playlist。master playlist（只有 EXT-X-STREAM-INF）会返回空 segs，
/// 由调用方判断后拒绝——B 站直播给的是 media playlist。
pub(crate) fn parse_m3u8(text: &str) -> Playlist {
    let mut media_seq: u64 = 0;
    let mut target: f64 = 1.0;
    let mut map: Option<String> = None;
    let mut segs = Vec::new();
    let mut pending_key = false;
    let mut pending_dur = 1.0f64;
    let mut idx: u64 = 0;

    for raw in text.lines() {
        let l = raw.trim();
        if l.is_empty() {
            continue;
        }
        if let Some(v) = l.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_seq = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = l.strip_prefix("#EXT-X-TARGETDURATION:") {
            let parsed: f64 = v.trim().parse().unwrap_or(1.0);
            target = if parsed > 0.2 { parsed } else { 0.2 };
        } else if let Some(v) = l.strip_prefix("#EXT-X-MAP:") {
            map = extract_attr_uri(v);
        } else if let Some(v) = l.strip_prefix("#EXT-BILI-AUX:") {
            // 形如 a15e9b|K|141945|13201905
            pending_key = v.split('|').nth(1).map(|f| f == "K").unwrap_or(false);
        } else if let Some(v) = l.strip_prefix("#EXTINF:") {
            pending_dur = v
                .split(',')
                .next()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .unwrap_or(1.0);
        } else if !l.starts_with('#') {
            segs.push(MediaSeg {
                seq: media_seq + idx,
                uri: l.to_string(),
                key: pending_key,
                duration: pending_dur,
            });
            idx += 1;
            pending_key = false;
            pending_dur = 1.0;
        }
    }

    Playlist { map, target, segs }
}

fn extract_attr_uri(attrs: &str) -> Option<String> {
    let start = attrs.find("URI=\"")? + 5;
    let rest = &attrs[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

struct UrlParts {
    dir: String,
    query: String,
}

fn split_url(u: &str) -> UrlParts {
    let (path, query) = match u.find('?') {
        Some(i) => (&u[..i], &u[i + 1..]),
        None => (u, ""),
    };
    let dir = match path.rfind('/') {
        Some(i) => &path[..=i],
        None => path,
    };
    UrlParts {
        dir: dir.to_string(),
        query: query.to_string(),
    }
}

fn join_url(dir: &str, query: &str, name: &str) -> String {
    if name.starts_with("http://") || name.starts_with("https://") {
        return name.to_string();
    }
    let name = name.trim_start_matches('/');
    if query.is_empty() {
        format!("{dir}{name}")
    } else {
        format!("{dir}{name}?{query}")
    }
}

/// master playlist 里第一路流的 URI（跳过注释和空行）
fn pick_master_uri(text: &str) -> Option<String> {
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        return Some(t.to_string());
    }
    None
}

/// B 站 fMP4 的对外地址常常是 **master playlist**（`#EXT-X-STREAM-INF` + 一路子 m3u8），
/// 里面没有 `EXT-X-MAP`。不先剥掉这一层，就会误判成"取不到 init 段"。
/// 只取第一路（B 站 master 一般只给一个码率）。
fn resolve_master(c: &reqwest::blocking::Client, url: &str) -> Result<String, String> {
    let b = fetch(c, url)?;
    let text = String::from_utf8_lossy(&b);
    if !text.contains("#EXT-X-STREAM-INF") {
        return Ok(url.to_string());
    }
    let rel = pick_master_uri(&text).ok_or_else(|| "master playlist 里没有可用流".to_string())?;
    let parts = split_url(url);
    Ok(join_url(&parts.dir, &parts.query, &rel))
}

fn fetch(c: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>, String> {
    let mut resp = c
        .get(url)
        .header("Referer", "https://live.bilibili.com/")
        .header("Origin", "https://live.bilibili.com")
        .send()
        .map_err(|e| format!("请求失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let mut buf = Vec::new();
    resp.read_to_end(&mut buf)
        .map_err(|e| format!("读响应失败: {e}"))?;
    Ok(buf)
}

/// 遍历一层 box，返回 (offset, size, type)
fn box_list(buf: &[u8], start: usize, end: usize) -> Vec<(usize, usize, [u8; 4])> {
    let mut out = Vec::new();
    let mut p = start;
    while p + 8 <= end && p + 8 <= buf.len() {
        let sz = u32::from_be_bytes([buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]) as usize;
        let typ = [buf[p + 4], buf[p + 5], buf[p + 6], buf[p + 7]];
        let (size, _hdr) = if sz == 1 {
            if p + 16 > end || p + 16 > buf.len() {
                break;
            }
            let mut v: usize = 0;
            for i in 0..8 {
                v = (v << 8) | buf[p + 8 + i] as usize;
            }
            (v, 16usize)
        } else if sz == 0 {
            (end - p, 8usize)
        } else {
            (sz, 8usize)
        };
        if size < 8 || p + size > end || p + size > buf.len() {
            break;
        }
        out.push((p, size, typ));
        p += size;
    }
    out
}

fn box_header_len(buf: &[u8], off: usize) -> usize {
    if off + 8 <= buf.len()
        && u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) == 1
    {
        16
    } else {
        8
    }
}

/// 把分片里所有 `traf > tfdt` 的 baseMediaDecodeTime 减去该轨在本段的起点。
/// `base` 为空时自动记录起点（即段的第一片），之后各片沿用。
fn shift_tfdt(buf: &mut [u8], base: &mut HashMap<u32, u64>) -> Result<(), String> {
    let len = buf.len();
    for (off, size, typ) in box_list(buf, 0, len) {
        if &typ != b"moof" {
            continue;
        }
        let inner = off + box_header_len(buf, off);
        for (toff, tsize, ttyp) in box_list(buf, inner, off + size) {
            if &ttyp != b"traf" {
                continue;
            }
            let tstart = toff + box_header_len(buf, toff);
            let mut track_id: Option<u32> = None;
            let mut tfdt_pos: Option<usize> = None;
            for (soff, _ssize, styp) in box_list(buf, tstart, toff + tsize) {
                let bstart = soff + box_header_len(buf, soff);
                if &styp == b"tfhd" {
                    if bstart + 8 <= buf.len() {
                        track_id = Some(u32::from_be_bytes([
                            buf[bstart + 4],
                            buf[bstart + 5],
                            buf[bstart + 6],
                            buf[bstart + 7],
                        ]));
                    }
                } else if &styp == b"tfdt" {
                    tfdt_pos = Some(bstart);
                }
            }
            let (Some(tid), Some(p)) = (track_id, tfdt_pos) else {
                continue;
            };
            if p + 4 > buf.len() {
                continue;
            }
            let ver = buf[p];
            if ver == 1 && p + 12 <= buf.len() {
                let v = u64::from_be_bytes([
                    buf[p + 4],
                    buf[p + 5],
                    buf[p + 6],
                    buf[p + 7],
                    buf[p + 8],
                    buf[p + 9],
                    buf[p + 10],
                    buf[p + 11],
                ]);
                let start = *base.entry(tid).or_insert(v);
                let shifted = v.saturating_sub(start);
                buf[p + 4..p + 12].copy_from_slice(&shifted.to_be_bytes());
            } else if p + 8 <= buf.len() {
                let v = u32::from_be_bytes([buf[p + 4], buf[p + 5], buf[p + 6], buf[p + 7]]) as u64;
                let start = *base.entry(tid).or_insert(v);
                let shifted = (v.saturating_sub(start)) as u32;
                buf[p + 4..p + 8].copy_from_slice(&shifted.to_be_bytes());
            }
        }
    }
    Ok(())
}

/// 切段判定：到时长/体积（`over_limits`）必切；按标题切段时，标题变了也切。
/// `now_title` 为 `None` 表示这一片没去查标题（开关关着，或被 2 秒节流挡下）。
fn should_split(over_limits: bool, seg_title: Option<&str>, now_title: Option<&str>) -> bool {
    if over_limits {
        return true;
    }
    match (seg_title, now_title) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// 录制一路 HLS 直播，直到 stop / 断流 / 出错。
pub fn record_hls<F, G, H, I>(
    client: &reqwest::blocking::Client,
    m3u8_url: &str,
    limits: Limits,
    stop: &AtomicBool,
    // 手动切片请求：置位后落到下一个关键帧分片才切
    split_req: &AtomicBool,
    cut_by_title: bool,
    title_of: I,
    mut next_path: F,
    mut on_progress: G,
    mut on_segment: H,
) -> Result<SessionOut, String>
where
    F: FnMut() -> PathBuf,
    G: FnMut(u64, u64),
    H: FnMut(&SegmentInfo),
    I: Fn() -> String,
{
    // master playlist 先剥一层，拿到真正带分片的那路 m3u8
    let resolved = resolve_master(client, m3u8_url)?;
    let m3u8_url = resolved.as_str();
    let parts = split_url(m3u8_url);

    let mut init_bytes: Option<Vec<u8>> = None;
    let mut init_uri: Option<String> = None;

    let mut last_seq: Option<u64> = None;
    let mut file: Option<std::fs::File> = None;
    let mut cur_path = PathBuf::new();
    let mut seg_bytes: u64 = 0;
    let mut seg_parts: u64 = 0;
    let mut seg_media: f64 = 0.0;
    let mut seg_first_seq: u64 = 0;
    let mut seg_started = Instant::now();
    let mut tfdt_base: HashMap<u32, u64> = HashMap::new();

    let mut segments: Vec<SegmentInfo> = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut last_report = Instant::now();
    // 按标题切段：记住本段开始时的标题，之后变了才切
    let mut seg_title: Option<String> = None;
    let mut last_title_check = Instant::now();

    // 诊断计数：服务模式下 stderr 重定向到文件就能看到丢了多少片
    let mut n_ok: u64 = 0;
    let mut n_fail: u64 = 0;
    let mut n_rounds: u64 = 0;
    let mut t_m3u8 = Duration::ZERO;
    let mut t_seg = Duration::ZERO;

    // 轮询节流状态：没有它，CDN 秒回时循环会退化成高频空转，
    // 每轮都要一次 m3u8 请求（复用了连接也可能重握手）+ 一次解析，CPU 全耗在这上面。
    let mut last_round: Option<Instant> = None;
    let mut target_hint: f64 = 1.0;
    let mut idle_rounds: u32 = 0;
    let mut n_gap: u64 = 0;

    let reason: StopReason;

    loop {
        if stop.load(Ordering::Relaxed) {
            reason = StopReason::Stopped;
            break;
        }

        // 0) 每轮之间强制最小间隔：按分片目标时长的一半算，下限 300ms、上限 1.5s。
        //    这是防 CPU 跑满的第一道闸，和下面"没新片才等"的逻辑互不依赖。
        let gap = Duration::from_millis(((target_hint * 500.0) as u64).clamp(300, 1500));
        if let Some(t) = last_round {
            let since = t.elapsed();
            if since < gap {
                std::thread::sleep(gap - since);
            }
        }
        last_round = Some(Instant::now());

        // 1) 拉 m3u8，失败重试；连续失败就当断流
        let _t = Instant::now();
        let mut text: Option<String> = None;
        for attempt in 0..M3U8_RETRIES {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            match fetch(client, m3u8_url) {
                Ok(b) => {
                    text = Some(String::from_utf8_lossy(&b).to_string());
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(400 + attempt as u64 * 400)),
            }
        }
        t_m3u8 += _t.elapsed();
        let Some(text) = text else {
            reason = StopReason::StreamEnd;
            break;
        };

        let pl = parse_m3u8(&text);
        target_hint = pl.target;
        if pl.segs.is_empty() {
            // 可能是 master playlist 或者流停了
            std::thread::sleep(Duration::from_millis(1000));
            continue;
        }

        // 2) init（EXT-X-MAP）。URI 变了说明编码参数换了，必须重开段
        let map_now = pl.map.clone();
        let need_new_seg_for_init = match (&init_uri, &map_now) {
            (Some(old), Some(new)) => old != new,
            (Some(_), None) => false,
            _ => false,
        };
        if init_bytes.is_none() || need_new_seg_for_init {
            if let Some(m) = &map_now {
                let url = join_url(&parts.dir, &parts.query, m);
                let mut got = None;
                for _ in 0..SEG_RETRIES {
                    if let Ok(b) = fetch(client, &url) {
                        got = Some(b);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
                match got {
                    Some(b) => {
                        init_bytes = Some(b);
                        init_uri = Some(m.clone());
                        if need_new_seg_for_init && file.is_some() {
                            // 收掉当前段，下一片重新开头
                            close_segment(
                                &mut file,
                                &mut segments,
                                &cur_path,
                                seg_bytes,
                                seg_parts,
                                seg_media,
                                seg_first_seq,
                                &mut on_segment,
                            );
                            seg_bytes = 0;
                            seg_parts = 0;
                            seg_media = 0.0;
                            tfdt_base.clear();
                        }
                    }
                    None => {
                        std::thread::sleep(Duration::from_millis(800));
                        continue;
                    }
                }
            } else if init_bytes.is_none() {
                return Err("m3u8 里没有 EXT-X-MAP，取不到 init 段".to_string());
            }
        }

        // 3) 挑出没下过的分片
        n_rounds += 1;
        let mut pending: Vec<MediaSeg> = match last_seq {
            None => pl.segs.clone(),
            Some(ls) => pl.segs.iter().filter(|s| s.seq > ls).cloned().collect(),
        };
        // 单轮最多追 8 片：窗口异常大时不至于一口气把带宽和 CPU 拉满，
        // 剩下的下一轮继续（last_seq 只推进到已下完的片，不会漏）。
        const MAX_SEGS_PER_ROUND: usize = 8;
        if pending.len() > MAX_SEGS_PER_ROUND {
            pending.truncate(MAX_SEGS_PER_ROUND);
        }

        // 窗口滑过去了就会留下空洞：last_seq 到窗口首片之间有断层，说明漏片了
        if let Some(ls) = last_seq {
            if let Some(first) = pl.segs.first() {
                if first.seq > ls + 1 {
                    n_gap += 1;
                    // 别每轮都刷 stderr（服务模式下会写文件），前 3 次 + 之后每 50 次一条
                    if n_gap <= 3 || n_gap % 50 == 0 {
                        eprintln!(
                            "[hls] 漏片 {} 个：上次到 #{}，窗口首片 #{}(共 {} 次)",
                            first.seq - ls - 1,
                            ls,
                            first.seq,
                            n_gap
                        );
                    }
                }
            }
        }

        if pending.is_empty() {
            // 空转越久等越久（最多再加 800ms），防止流卡住时死循环拉 m3u8
            idle_rounds = idle_rounds.saturating_add(1);
            let extra = (idle_rounds.min(5) as u64) * 150;
            std::thread::sleep(Duration::from_millis(extra));
            continue;
        }
        idle_rounds = 0;

        let fails_before = n_fail;

        // 先把本轮要的片并行下下来，再按 seq 顺序落盘。
        // 原来一片下完再下下一片，4K 流单轮 8 片就是 8 个 RTT 串起来，很容易追不上直播进度；
        // 下载可以乱序，写盘必须有序（moof/mdat 顺序决定播放），所以分成两段。
        let mut fetched: std::collections::HashMap<u64, Vec<u8>> =
            std::collections::HashMap::with_capacity(pending.len());
        let _t_pre = Instant::now();
        std::thread::scope(|sc| {
            let mut handles = Vec::with_capacity(pending.len());
            for seg in &pending {
                let url = join_url(&parts.dir, &parts.query, &seg.uri);
                let c = client.clone();
                handles.push(sc.spawn(move || {
                    let mut got: Option<Vec<u8>> = None;
                    for _ in 0..SEG_RETRIES {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        match fetch(&c, &url) {
                            Ok(b) if !b.is_empty() => {
                                got = Some(b);
                                break;
                            }
                            _ => std::thread::sleep(Duration::from_millis(250)),
                        }
                    }
                    (seg.seq, got)
                }));
            }
            for h in handles {
                if let Ok((seq, Some(b))) = h.join() {
                    fetched.insert(seq, b);
                }
            }
        });
        t_seg += _t_pre.elapsed();

        for seg in pending {
            if stop.load(Ordering::Relaxed) {
                // 只跳出这一层，外层循环末尾会统一收尾
                last_seq = Some(seg.seq.saturating_sub(1));
                break;
            }

            // 该切段了吗？只在关键帧分片上切（HLS 分片本身从关键帧开始）
            let mut split_now = false;
            if file.is_some() && seg.key {
                // 手动切片：落一次就够，Swap 顺手把请求清掉
                if split_req.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    split_now = true;
                }
                let over = limits.over(seg_started.elapsed().as_secs_f64(), seg_bytes);
                // 标题检查节流 2 秒：标题不会一秒一变，没必要每片都抢一次 App 锁。
                // 已经到时长/体积的非查不可，这时就不用再看标题了。
                let now_title = if cut_by_title
                    && !over
                    && seg_title.is_some()
                    && last_title_check.elapsed() >= Duration::from_secs(2)
                {
                    last_title_check = Instant::now();
                    Some(title_of())
                } else {
                    None
                };
                split_now |= should_split(over, seg_title.as_deref(), now_title.as_deref());
            }
            if split_now {
                close_segment(
                    &mut file,
                    &mut segments,
                    &cur_path,
                    seg_bytes,
                    seg_parts,
                    seg_media,
                    seg_first_seq,
                    &mut on_segment,
                );
                seg_bytes = 0;
                seg_parts = 0;
                seg_media = 0.0;
                tfdt_base.clear();
            }

            // 开新段：先落 init
            if file.is_none() {
                let p = next_path();
                if let Some(dir) = p.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let mut f = std::fs::File::create(&p).map_err(|e| format!("建文件失败: {e}"))?;
                if let Some(ib) = &init_bytes {
                    f.write_all(ib).map_err(|e| format!("写 init 失败: {e}"))?;
                }
                file = Some(f);
                cur_path = p;
                seg_first_seq = seg.seq;
                seg_started = Instant::now();
                tfdt_base.clear();
                // 新段以这一刻的标题为基准
                if cut_by_title {
                    seg_title = Some(title_of());
                }
            }

            // 用预取结果；没下到的这一片跳过（不让整段卡死）
            let Some(mut data) = fetched.remove(&seg.seq) else {
                n_fail += 1;
                last_seq = Some(seg.seq);
                continue;
            };
            n_ok += 1;

            shift_tfdt(&mut data, &mut tfdt_base)?;

            if let Some(f) = file.as_mut() {
                f.write_all(&data).map_err(|e| format!("写盘失败: {e}"))?;
            }
            let n = data.len() as u64;
            seg_bytes += n;
            total_bytes += n;
            seg_parts += 1;
            seg_media += seg.duration;
            last_seq = Some(seg.seq);

            if last_report.elapsed() >= Duration::from_millis(800) {
                last_report = Instant::now();
                on_progress(seg_bytes, total_bytes);
            }
        }

        // 这一轮有片拿不到就退一下：连续 404 时每片本来就有 250ms×重试，
        // 但整轮全失败时立刻重来会把循环打满，这里再加一层
        if n_fail > fails_before {
            let wait = 150u64 * (n_fail - fails_before).min(4);
            std::thread::sleep(Duration::from_millis(wait));
        }

        if stop.load(Ordering::Relaxed) {
            reason = StopReason::Stopped;
            break;
        }
    }

    // 收尾
    close_segment(
        &mut file,
        &mut segments,
        &cur_path,
        seg_bytes,
        seg_parts,
        seg_media,
        seg_first_seq,
        &mut on_segment,
    );
    on_progress(seg_bytes, total_bytes);

    eprintln!(
        "[hls] 会话结束 取到 {} 片 / 失败 {} 片 / 轮询 {} 次 / 漏片 {} 次 / 拉 m3u8 {:.1}s / 下分片 {:.1}s / 共 {:.1} MB",
        n_ok,
        n_fail,
        n_rounds,
        n_gap,
        t_m3u8.as_secs_f64(),
        t_seg.as_secs_f64(),
        total_bytes as f64 / 1_048_576.0
    );

    Ok(SessionOut {
        engine: "hls",
        segments,
        total_bytes,
        reason,
    })
}

#[allow(clippy::too_many_arguments)]
fn close_segment(
    file: &mut Option<std::fs::File>,
    out: &mut Vec<SegmentInfo>,
    path: &PathBuf,
    bytes: u64,
    parts: u64,
    media: f64,
    first_seq: u64,
    on_seg: &mut dyn FnMut(&SegmentInfo),
) {
    if let Some(mut f) = file.take() {
        let _ = f.flush();
        if parts > 0 {
            let si = SegmentInfo {
                path: path.clone(),
                bytes,
                tags: parts,
                first_ts: 0.0,
                last_ts: media,
                // HLS 这里记的是首个分片的媒体序号，每个序号约 1 秒
                base_ts: first_seq.min(u32::MAX as u64) as u32,
            };
            out.push(si.clone());
            on_seg(&si);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_real_playlist() {
        let text = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA-SEQUENCE:429383488\n\
#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"h1796567598.m4s\"\n\
#EXT-BILI-AUX:a15e9b|K|141945|13201905\n#EXTINF:1.00,141945|13201905\n429383488.m4s\n\
#EXT-BILI-AUX:a16272|N|13c0b7|7c9d361f\n#EXTINF:1.00,13c0b7|7c9d361f\n429383489.m4s\n";
        let pl = parse_m3u8(text);
        assert_eq!(pl.map.as_deref(), Some("h1796567598.m4s"));
        assert_eq!(pl.target, 1.0);
        assert_eq!(pl.segs.len(), 2);
        assert_eq!(pl.segs[0].seq, 429383488);
        assert!(pl.segs[0].key);
        assert!(!pl.segs[1].key);
        assert_eq!(pl.segs[1].seq, 429383489);
    }

    #[test]
    fn url_join() {
        let p = split_url("https://h.example.com/a/b/index.m3u8?expires=1&qn=10000");
        assert_eq!(p.dir, "https://h.example.com/a/b/");
        assert_eq!(p.query, "expires=1&qn=10000");
        assert_eq!(
            join_url(&p.dir, &p.query, "429383488.m4s"),
            "https://h.example.com/a/b/429383488.m4s?expires=1&qn=10000"
        );
    }

    #[test]
    fn picks_first_master_variant() {
        let text = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=2560000\nhttps://cdn.example.com/live/index.m3u8?a=1\n";
        assert_eq!(
            pick_master_uri(text).as_deref(),
            Some("https://cdn.example.com/live/index.m3u8?a=1")
        );
        assert_eq!(pick_master_uri("#EXTM3U\n#EXT-X-ENDLIST\n"), None);
    }

    #[test]
    fn split_logic_covers_limits_title_and_throttle() {
        // 到时长/体积：无条件切，标题没查也不影响
        assert!(should_split(true, Some("A"), None));
        assert!(should_split(true, None, None));

        // 按标题切段：标题变了才切
        assert!(should_split(false, Some("A"), Some("B")));
        assert!(!should_split(false, Some("A"), Some("A")));

        // 被 2 秒节流挡下（now_title=None）：不切，不能因为"没查到标题"就切
        assert!(!should_split(false, Some("A"), None));

        // 段标题还没记（按标题切段是关着的）：不切
        assert!(!should_split(false, None, Some("B")));
    }

    #[test]
    fn tfdt_shift() {
        // 手工拼一个最小 moof: moof{ traf{ tfhd(track 1), tfdt(ver1, 90000) } }
        let mut body = Vec::new();
        // tfhd: size=20, type=tfhd, ver+flags(4), track_id(4), 预留(4)
        body.extend_from_slice(&20u32.to_be_bytes());
        body.extend_from_slice(b"tfhd");
        body.extend_from_slice(&[0, 0, 0, 0]);
        body.extend_from_slice(&1u32.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        // tfdt: size=20, type=tfdt, ver=1 + flags, 64bit value
        body.extend_from_slice(&20u32.to_be_bytes());
        body.extend_from_slice(b"tfdt");
        body.extend_from_slice(&[1, 0, 0, 0]);
        body.extend_from_slice(&90000u64.to_be_bytes());

        // traf 盒 = 8 头 + body
        let mut traf = Vec::new();
        traf.extend_from_slice(&(8 + body.len() as u32).to_be_bytes());
        traf.extend_from_slice(b"traf");
        traf.extend_from_slice(&body);

        // moof 盒 = 8 头 + traf
        let mut b = Vec::new();
        b.extend_from_slice(&(8 + traf.len() as u32).to_be_bytes());
        b.extend_from_slice(b"moof");
        b.extend_from_slice(&traf);
        assert_eq!(b.len(), 56);

        let mut base = std::collections::HashMap::new();
        shift_tfdt(&mut b, &mut base).unwrap();
        // 第一片：起点即自身，归零。value 在 moof(8)+traf(8)+tfhd(20)+tfdt头(8)+verflags(4) = 48
        let p = 48;
        let v = u64::from_be_bytes(b[p..p + 8].try_into().unwrap());
        assert_eq!(v, 0);

        // 第二片：同轨 tfdt=99000，应变成 9000（相对段起点 1 秒）
        let mut b2 = b.clone();
        b2[48..56].copy_from_slice(&99000u64.to_be_bytes());
        shift_tfdt(&mut b2, &mut base).unwrap();
        let v2 = u64::from_be_bytes(b2[48..56].try_into().unwrap());
        assert_eq!(v2, 9000);
    }
}
