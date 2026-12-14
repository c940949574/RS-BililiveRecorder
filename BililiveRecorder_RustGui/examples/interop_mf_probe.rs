//! 端到端验证：MF 硬解 → VideoProcessor 转 BGRA → WGL interop → GL 采样。
//!
//! 这是"零拷贝上屏"真正的那条链路，跑通就说明播放器可以直接用。
//! 跑法：`cargo run --release --example interop_mf_probe`

#![allow(non_snake_case)]
#![allow(dead_code, unused_imports)] // 这些文件用 #[path] 把 src 整个编进来，未用到的分支不算问题
#[path = "../src/media/mod.rs"]
mod media;

use std::ffi::c_void;
use std::time::Instant;

use media::{MediaCodec, MediaGpuDecoder, MediaInterop, create_device, vendor_of_renderer};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::GetDC;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WNDCLASSW, WS_POPUP,
};

const PATH_AVC: &str = r"D:\temp\rstest\avc.flv";
const PATH_HEVC: &str = r"D:\temp\rstest\hevc.flv";
const PATH_AV1: &str = r"D:\temp\rstest\av1_1080p60.mp4";

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Pfd {
    n_size: u16,
    n_version: u16,
    dw_flags: u32,
    i_pixel_type: u8,
    c_color_bits: u8,
    c_red_bits: u8,
    c_red_shift: u8,
    c_green_bits: u8,
    c_green_shift: u8,
    c_blue_bits: u8,
    c_blue_shift: u8,
    c_alpha_bits: u8,
    c_alpha_shift: u8,
    c_accum_bits: u8,
    c_accum_red_bits: u8,
    c_accum_green_bits: u8,
    c_accum_blue_bits: u8,
    c_accum_alpha_bits: u8,
    c_depth_bits: u8,
    c_stencil_bits: u8,
    c_aux_buffers: u8,
    i_layer_type: u8,
    b_reserved: u8,
    dw_layer_mask: u32,
    dw_visible_mask: u32,
    dw_damage_mask: u32,
}

const PFD_DRAW_TO_WINDOW: u32 = 0x0000_0004;
const PFD_SUPPORT_OPENGL: u32 = 0x0000_0020;

#[link(name = "gdi32")]
unsafe extern "system" {
    fn ChoosePixelFormat(hdc: *mut c_void, ppfd: *const Pfd) -> i32;
    fn SetPixelFormat(hdc: *mut c_void, format: i32, ppfd: *const Pfd) -> i32;
    fn SwapBuffers(hdc: *mut c_void) -> i32;
}

#[link(name = "opengl32")]
unsafe extern "system" {
    fn wglCreateContext(hdc: *mut c_void) -> *mut c_void;
    fn wglDeleteContext(h: *mut c_void) -> i32;
    fn wglMakeCurrent(hdc: *mut c_void, h: *mut c_void) -> i32;
    fn glGetString(name: u32) -> *const u8;
    fn glGenTextures(n: i32, out: *mut u32);
    fn glBindTexture(target: u32, tex: u32);
    fn glTexImage2D(
        target: u32,
        level: i32,
        internal: i32,
        w: i32,
        h: i32,
        border: i32,
        format: u32,
        ty: u32,
        data: *const c_void,
    );
    fn glTexParameteri(target: u32, pname: u32, val: i32);
    fn glViewport(x: i32, y: i32, w: i32, h: i32);
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glClear(mask: u32);
    fn glEnable(cap: u32);
    fn glBegin(mode: u32);
    fn glEnd();
    fn glTexCoord2f(s: f32, t: f32);
    fn glVertex2f(x: f32, y: f32);
    fn glFinish();
    fn glReadPixels(x: i32, y: i32, w: i32, h: i32, format: u32, ty: u32, pixels: *mut c_void);
}

const GL_RENDERER: u32 = 0x1F01;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_RGBA8: i32 = 0x8058;
const GL_BGRA: u32 = 0x80E1;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_LINEAR: i32 = 0x2601;
const GL_CLAMP_TO_EDGE: i32 = 0x812F;
const GL_QUADS: u32 = 0x0007;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;

fn gl_str(name: u32) -> String {
    unsafe {
        let p = glGetString(name);
        if p.is_null() {
            return String::new();
        }
        let bytes = std::slice::from_raw_parts(p, 512);
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(512);
        String::from_utf8_lossy(&bytes[..end]).to_string()
    }
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, wp, lp) }
}

/// 一段素材：解码输入帧 + 参数集
struct Clip {
    codec: MediaCodec,
    seq: Option<Vec<u8>>,
    frames: Vec<Vec<u8>>,
    w: u32,
    h: u32,
    fps: u32,
}

fn load_clip(path: &str) -> Option<Clip> {
    if path.ends_with(".flv") {
        let f = media::load(std::path::Path::new(path)).ok()?;
        let seq = f
            .frames
            .first()
            .map(|fr| f.data[..fr.range.start].to_vec())
            .filter(|v| !v.is_empty());
        Some(Clip {
            codec: f.codec,
            seq,
            frames: f
                .frames
                .iter()
                .map(|fr| f.data[fr.range.clone()].to_vec())
                .collect(),
            w: f.width as u32,
            h: f.height as u32,
            fps: f.fps.round().max(1.0) as u32,
        })
    } else {
        let mut s = media::MediaMp4Stream::open(path).ok()?;
        // mp4 要先把索引/数据扫完，frames 才会被填满
        loop {
            match s.poll() {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let n = s.frames.len();
        let mut frames = Vec::with_capacity(n);
        for i in 0..n {
            match s.read_frame(i) {
                Ok(b) => frames.push(b),
                Err(_) => break,
            }
        }
        let (w, h) = s.probe_size().ok()?;
        Some(Clip {
            codec: s.codec.unwrap_or(MediaCodec::Av1),
            seq: None,
            frames,
            w: w as u32,
            h: h as u32,
            fps: s.fps().round().max(1.0) as u32,
        })
    }
}

fn main() {
    unsafe {
        let hinst = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(e) => {
                println!("拿模块句柄失败：{e}");
                return;
            }
        };
        let mut wc = WNDCLASSW::default();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst.into();
        wc.lpszClassName = windows::core::w!("RSInteropMfProbe");
        RegisterClassW(&wc);

        let win = 512i32;
        let hwnd = match CreateWindowExW(
            Default::default(),
            windows::core::w!("RSInteropMfProbe"),
            windows::core::w!("probe"),
            WS_POPUP,
            0,
            0,
            win,
            win,
            None,
            None,
            hinst,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                println!("建窗口失败：{e}");
                return;
            }
        };
        let hdc = GetDC(hwnd);
        if hdc.is_invalid() {
            println!("拿 DC 失败");
            return;
        }
        let hdc_p = hdc.0 as *mut c_void;

        let mut pfd = Pfd::default();
        pfd.n_size = std::mem::size_of::<Pfd>() as u16;
        pfd.n_version = 1;
        pfd.dw_flags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL;
        pfd.c_color_bits = 32;
        pfd.c_depth_bits = 24;
        let pf = ChoosePixelFormat(hdc_p, &pfd);
        if pf == 0 {
            println!("没有可用像素格式");
            return;
        }
        SetPixelFormat(hdc_p, pf, &pfd);
        let hglrc = wglCreateContext(hdc_p);
        if hglrc.is_null() || wglMakeCurrent(hdc_p, hglrc) == 0 {
            println!("GL context 建不起来");
            return;
        }

        let renderer = gl_str(GL_RENDERER);
        let vendor = vendor_of_renderer(&renderer);
        // 扩展查询必须在 context 挂着的时候做
        let interop_ok = media::interop_available();
        println!("GL_RENDERER : {renderer}");
        // 解码期间先把 GL context 释放掉：MF 在自己的线程里用 D3D11，
        // 同一个线程上挂着 WGL context 会让驱动的锁打架。
        let _ = wglMakeCurrent(hdc_p, std::ptr::null_mut());
        println!("按厂商 0x{vendor:04X} 建 D3D11 设备（必须和 GL 同卡）");
        if vendor == 0 {
            println!("认不出厂商，退出");
            return;
        }

        let Some(gpu) = create_device(vendor) else {
            println!("建 D3D11 设备失败");
            return;
        };
        println!("D3D11 设备：就绪");

        if !interop_ok {
            println!("驱动没有 WGL_NV_DX_interop，退出");
            return;
        }
        // ---- 逐格式跑 ----
        for path in [PATH_AVC, PATH_HEVC, PATH_AV1] {
            println!("\n===== {} =====", path.rsplit('\\').next().unwrap_or(path));
            let Some(clip) = load_clip(path) else {
                println!("  素材读不出来，跳过");
                continue;
            };
            println!(
                "  {:?} {}x{}@{}，{} 帧",
                clip.codec,
                clip.w,
                clip.h,
                clip.fps,
                clip.frames.len()
            );

            let mut dec = match MediaGpuDecoder::new(
                &gpu.dev,
                &gpu.ctx,
                clip.codec,
                clip.w,
                clip.h,
                clip.fps,
                clip.seq.as_deref(),
            ) {
                Some(d) => d,
                None => {
                    println!("  解码器建不起来");
                    continue;
                }
            };
            // 喂 300 帧，拿最后一帧真画面

            // 喂够 60 帧，拿一帧真画面
            let fdur = 10_000_000 / clip.fps.max(1) as i64;
            let t0 = Instant::now();
            let mut last = None;
            let mut n_out = 0usize;
            let limit = clip.frames.len().min(300);
            for i in 0..limit {
                if let Some(f) = dec.decode(&clip.frames[i], i as i64 * fdur, fdur) {
                    n_out += 1;
                    last = Some(f);
                }
            }
            let el = t0.elapsed().as_secs_f64();
            println!(
                "  喂 {limit} 帧 → 出 {n_out} 帧，{:.1} 帧/秒",
                n_out as f64 / el
            );
            let Some(frame) = last else {
                println!("  一帧都没解出来");
                continue;
            };
            println!("  纹理 {}x{}", frame.w, frame.h);

            // 上屏前把 GL context 重新拿回来
            let _ = wglMakeCurrent(hdc_p, hglrc);

            // ---- 注册给 GL ----
            let mut gltex: u32 = 0;
            glGenTextures(1, &mut gltex);
            glBindTexture(GL_TEXTURE_2D, gltex);
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                GL_RGBA8,
                frame.w as i32,
                frame.h as i32,
                0,
                GL_BGRA,
                GL_UNSIGNED_BYTE,
                std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

            let Some(it) = MediaInterop::open(&gpu.dev) else {
                println!("  interop 设备打不开");
                continue;
            };
            let Some(tex) = it.register(&frame.texture, gltex) else {
                println!("  纹理注册失败（跨卡？）");
                continue;
            };
            println!("  interop 注册成功");

            // ---- 锁住 → 画满窗口 → 读像素 ----
            let ok_lock = it.lock(&tex);
            glViewport(0, 0, win, win);
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            glEnable(GL_TEXTURE_2D);
            glBindTexture(GL_TEXTURE_2D, gltex);
            glBegin(GL_QUADS);
            glTexCoord2f(0.0, 0.0);
            glVertex2f(-1.0, -1.0);
            glTexCoord2f(1.0, 0.0);
            glVertex2f(1.0, -1.0);
            glTexCoord2f(1.0, 1.0);
            glVertex2f(1.0, 1.0);
            glTexCoord2f(0.0, 1.0);
            glVertex2f(-1.0, 1.0);
            glEnd();
            glFinish();
            it.unlock(&tex);
            SwapBuffers(hdc_p);

            let mut px = [0u8; 4];
            glReadPixels(
                win / 2,
                win / 2,
                1,
                1,
                GL_BGRA,
                GL_UNSIGNED_BYTE,
                px.as_mut_ptr() as *mut c_void,
            );
            println!(
                "  f_lock={ok_lock} GL 中心像素 BGRA=({},{},{},{})",
                px[0], px[1], px[2], px[3]
            );
            if px[0] > 12 || px[1] > 12 || px[2] > 12 {
                println!("  ✅ GL 真的采到了硬解画面");
            } else {
                println!("  ⚠ 采到的是黑的");
            }

            // ---- lock/unlock 往返开销 ----
            const N: usize = 200;
            let t1 = Instant::now();
            for _ in 0..N {
                it.lock(&tex);
                glBindTexture(GL_TEXTURE_2D, gltex);
                glFinish();
                it.unlock(&tex);
            }
            let per = t1.elapsed().as_secs_f64() * 1000.0 / N as f64;
            println!(
                "  lock/unlock 往返 {per:.3} ms/次 → 上限 {:.0} 帧/秒",
                1000.0 / per
            );

            it.release(tex);
        }

        let _ = wglMakeCurrent(hdc_p, std::ptr::null_mut());
        let _ = wglDeleteContext(hglrc);
        let _ = DestroyWindow(hwnd);
    }
}
