use super::*;
use std::sync::OnceLock;

/// 定点系数表：BT.709 有限范围（16~235）→ RGB
pub struct MediaTables {
    /// Y' = (y-16) * 1.164，放大 1024 倍
    yt: [i32; 256],
    rv: [i32; 256],
    gu: [i32; 256],
    gv: [i32; 256],
    bu: [i32; 256],
}
pub fn tables() -> &'static MediaTables {
    static T: OnceLock<MediaTables> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = MediaTables {
            yt: [0; 256],
            rv: [0; 256],
            gu: [0; 256],
            gv: [0; 256],
            bu: [0; 256],
        };
        for i in 0..256 {
            let c = i as i32 - 16;
            let d = i as i32 - 128;
            t.yt[i] = (1.164 * c as f64 * 1024.0) as i32;
            t.rv[i] = (1.793 * d as f64 * 1024.0) as i32;
            t.gu[i] = (-0.213 * d as f64 * 1024.0) as i32;
            t.gv[i] = (-0.533 * d as f64 * 1024.0) as i32;
            t.bu[i] = (2.112 * d as f64 * 1024.0) as i32;
        }
        t
    })
}
/// 把一帧平面 YUV 4:2:0 转成 RGBA（每像素 4 字节），直接写进 `out`
#[allow(dead_code)] // 软解上屏路径的入口，测试与 examples 用它核对像素
pub fn to_rgba(src: &MediaYuv, out: &mut [u8]) {
    let (w, h) = (src.w, src.h);
    to_rgba_scaled(src, out, w, h);
}
/// 转成 `ow`×`oh` 的 RGBA。等比缩小走最近邻采样，输出缓冲按 ow×oh×4 准备。
///
/// 单线程转 1080p 要 8.7 ms，比解码本身还贵，60 帧根本陪不起；按行切带并行
/// 之后 4 线程 2.3 ms、8 线程 1.7 ms。缩到 720p 还能再省一半，并且少往 GPU
/// 传 4 MB。块太小的帧（比如缩略图）直接单线程，省得 spawn 比干活还久。
pub fn to_rgba_scaled(src: &MediaYuv, out: &mut [u8], ow: usize, oh: usize) {
    let t = tables();
    let (w, _h) = (src.w, src.h);
    debug_assert!(out.len() >= ow * oh * 4);
    // 只在真缩小时才需要列映射表
    let xmap: Vec<usize> = if ow == w {
        Vec::new()
    } else {
        (0..ow).map(|x| x * w / ow).collect()
    };
    let threads = if oh >= 128 {
        std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(4)
            .clamp(1, 8)
    } else {
        1
    };
    if threads <= 1 {
        rgba_rows(src, t, out, ow, oh, &xmap, 0, oh);
        return;
    }
    let band = oh.div_ceil(threads);
    std::thread::scope(|s| {
        for (i, chunk) in out.chunks_mut(band * ow * 4).enumerate() {
            let r0 = i * band;
            if r0 >= oh {
                break;
            }
            let r1 = (r0 + band).min(oh);
            let xm = &xmap;
            s.spawn(move || rgba_rows(src, t, chunk, ow, oh, xm, r0, r1));
        }
    });
}
/// 只转目标第 [r0, r1) 行，写进 `out` 的第 0 行开始，方便分块并行
#[allow(clippy::too_many_arguments)]
pub fn rgba_rows(
    src: &MediaYuv,
    t: &MediaTables,
    out: &mut [u8],
    ow: usize,
    oh: usize,
    xmap: &[usize],
    r0: usize,
    r1: usize,
) {
    let (w, h) = (src.w, src.h);
    let cw = w.div_ceil(2);
    let identity = ow == w && oh == h;
    for orow in r0..r1 {
        let line = &mut out[(orow - r0) * ow * 4..(orow - r0 + 1) * ow * 4];
        if identity {
            let yrow = &src.y[orow * w..orow * w + w];
            let urow = &src.u[(orow / 2) * cw..(orow / 2) * cw + cw];
            let vrow = &src.v[(orow / 2) * cw..(orow / 2) * cw + cw];
            // 每两个像素共用一组 U/V，省一半查表
            for col in (0..w).step_by(2) {
                let ci = col >> 1;
                let guv = t.gu[urow[ci] as usize] + t.gv[vrow[ci] as usize];
                let rv = t.rv[vrow[ci] as usize];
                let bu = t.bu[urow[ci] as usize];
                for k in 0..2.min(w - col) {
                    let yy = t.yt[yrow[col + k] as usize];
                    let r = ((yy + rv) >> 10).clamp(0, 255) as u8;
                    let g = ((yy + guv) >> 10).clamp(0, 255) as u8;
                    let b = ((yy + bu) >> 10).clamp(0, 255) as u8;
                    let px = u32::from_le_bytes([r, g, b, 255]);
                    line[(col + k) * 4..(col + k) * 4 + 4].copy_from_slice(&px.to_le_bytes());
                }
            }
        } else {
            let sy = orow * h / oh;
            let yrow = &src.y[sy * w..sy * w + w];
            let urow = &src.u[(sy / 2) * cw..(sy / 2) * cw + cw];
            let vrow = &src.v[(sy / 2) * cw..(sy / 2) * cw + cw];
            for (ox, &sx) in xmap.iter().enumerate() {
                let ci = sx >> 1;
                let yy = t.yt[yrow[sx] as usize];
                let r = ((yy + t.rv[vrow[ci] as usize]) >> 10).clamp(0, 255) as u8;
                let g = ((yy + t.gu[urow[ci] as usize] + t.gv[vrow[ci] as usize]) >> 10)
                    .clamp(0, 255) as u8;
                let b = ((yy + t.bu[urow[ci] as usize]) >> 10).clamp(0, 255) as u8;
                let px = u32::from_le_bytes([r, g, b, 255]);
                line[ox * 4..ox * 4 + 4].copy_from_slice(&px.to_le_bytes());
            }
        }
    }
}
/// 按显示档位算输出尺寸：等比缩、宽高取偶数（纹理对齐更友好）
pub fn scaled_size(w: usize, h: usize, max_h: Option<usize>) -> (usize, usize) {
    let Some(mh) = max_h else { return (w, h) };
    if mh >= h || h == 0 {
        return (w, h);
    }
    let oh = (mh & !1).max(2);
    let ow = ((w as u64 * oh as u64 / h as u64) as usize) & !1;
    (ow.max(2), oh)
}
// ---------------------------------------------------------------- 音轨
