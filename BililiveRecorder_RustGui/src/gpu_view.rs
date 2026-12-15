//! 零拷贝上屏：把解码器吐出来的 D3D11 BGRA 纹理，经 `WGL_NV_DX_interop2`
//! 直接当 GL 纹理采样，全程不进内存。
//!
//! 为什么要走 PaintCallback：egui 自己的纹理上传是 CPU 路径
//! （`ColorImage` → `tex.set` → `glTexSubImage2D`），1080p60 每帧 8MB 往上拷，
//! 一次就是 3~5ms，还占一条内存带宽。这里改成在 GL 绘制阶段插一段自己的绘制，
//! 显卡内部的纹理不动地方。

use crate::media::{
    MediaGpuDevice, MediaGpuFrame, MediaInterop, MediaInteropTex, interop_available,
};
use eframe::glow;
use eframe::glow::HasContext;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::Interface;

/// 四边形的两三角形（strip 顺序）+ 纹理坐标。
/// GL 纹理第 0 行在上，屏幕的 +Y 在上，所以上下要翻一次。
#[rustfmt::skip]
const QUAD: [f32; 16] = [
    // x,    y,    u,  v
    -1.0, -1.0, 0.0, 1.0,
     1.0, -1.0, 1.0, 1.0,
    -1.0,  1.0, 0.0, 0.0,
     1.0,  1.0, 1.0, 0.0,
];

const VS: &str = r#"#version 330 core
layout(location = 0) in vec2 pos;
layout(location = 1) in vec2 uv;
out vec2 v_uv;
void main() {
    v_uv = uv;
    gl_Position = vec4(pos, 0.0, 1.0);
}
"#;

const FS: &str = r#"#version 330 core
in vec2 v_uv;
out vec4 color;
uniform sampler2D tex;
uniform int swap_rb;
void main() {
    vec4 c = texture(tex, v_uv);
    // 正常情况（解码器输出 R8G8B8A8）直接采样就对；
    // 只有驱动不支持 RGBA 输出、退回 BGRA 时才需要在这里换一次通道
    color = vec4(swap_rb == 1 ? c.bgr : c.rgb, 1.0);
}
"#;

struct State {
    interop: Option<MediaInterop>,
    tex: Option<MediaInteropTex>,
    /// 当前注册的是哪张 D3D 纹理（指针, 宽, 高）
    src: Option<(usize, u32, u32)>,
    gl_tex: Option<glow::Texture>,
    prog: Option<glow::Program>,
    vbo: Option<glow::Buffer>,
    vao: Option<glow::VertexArray>,
    failed: bool,
    /// 换片/换分辨率时要求丢掉旧注册（必须在 GL 线程上做，所以只打标记）
    reset: bool,
}

/// 一帧的上屏器。解码线程 push，GL 线程 paint。
pub struct GpuPresenter {
    dev: MediaGpuDevice,
    /// 设备的厂商号，和 GL_RENDERER 对不上就不能注册（跨卡注册会直接崩）
    vendor: u32,
    /// 上屏链路整体失败（没有 interop 扩展 / 注册失败），上层据此退回 CPU 路径
    pub fail: Arc<AtomicBool>,
    /// 真正画出去多少帧，用来验证"没黑屏"
    painted: std::sync::atomic::AtomicU64,
    state: Mutex<State>,
    latest: Mutex<Option<MediaGpuFrame>>,
}

impl GpuPresenter {
    pub fn new(dev: MediaGpuDevice) -> Self {
        let vendor = crate::media::vendor_of_device(&dev.dev);
        Self {
            dev,
            vendor,
            fail: Arc::new(AtomicBool::new(false)),
            painted: std::sync::atomic::AtomicU64::new(0),
            state: Mutex::new(State {
                interop: None,
                tex: None,
                src: None,
                gl_tex: None,
                prog: None,
                vbo: None,
                vao: None,
                failed: false,
                reset: false,
            }),
            latest: Mutex::new(None),
        }
    }

    #[allow(dead_code)] // device/画了多少帧 只给探针示例读
    pub fn device(&self) -> &MediaGpuDevice {
        &self.dev
    }

    /// 解码线程送来一帧。只留最新的一张，旧的自然被释放。
    pub fn push(&self, f: MediaGpuFrame) {
        if let Ok(mut g) = self.latest.lock() {
            *g = Some(f);
        }
    }

    /// 换片、seek：下次绘制前把旧注册拆掉
    pub fn reset(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.reset = true;
        }
        if let Ok(mut g) = self.latest.lock() {
            *g = None;
        }
    }

    pub fn 失败了吗(&self) -> bool {
        self.fail.load(Ordering::Relaxed)
    }

    /// 手上还有没有一帧可画。暂停后解码停了，但这一帧要一直留在屏幕上
    pub fn has_frame(&self) -> bool {
        self.latest.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    /// 已经画出去多少帧（验证没黑屏用）
    #[allow(dead_code)] // 同上，只给探针示例读
    pub fn 画了多少帧(&self) -> u64 {
        self.painted.load(Ordering::Relaxed)
    }

    fn setup(&self, gl: &glow::Context, st: &mut State) -> bool {
        unsafe {
            let prog = match gl.create_program() {
                Ok(p) => p,
                Err(_) => return false,
            };
            let mut ok = true;
            for (kind, src) in [(glow::VERTEX_SHADER, VS), (glow::FRAGMENT_SHADER, FS)] {
                match gl.create_shader(kind) {
                    Ok(sh) => {
                        gl.shader_source(sh, src);
                        gl.compile_shader(sh);
                        if !gl.get_shader_compile_status(sh) {
                            ok = false;
                        }
                        gl.attach_shader(prog, sh);
                        gl.delete_shader(sh);
                    }
                    Err(_) => ok = false,
                }
            }
            if !ok {
                gl.delete_program(prog);
                return false;
            }
            gl.bind_attrib_location(prog, 0, "pos");
            gl.bind_attrib_location(prog, 1, "uv");
            gl.link_program(prog);
            if !gl.get_program_link_status(prog) {
                gl.delete_program(prog);
                return false;
            }
            let vbo = gl.create_buffer().ok();
            let vao = gl.create_vertex_array().ok();
            let (Some(vbo), Some(vao)) = (vbo, vao) else {
                return false;
            };
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            let bytes: &[u8] = std::slice::from_raw_parts(
                QUAD.as_ptr() as *const u8,
                std::mem::size_of_val(&QUAD),
            );
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STATIC_DRAW);
            let stride = 4 * 4;
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, stride, 0);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, stride, 8);
            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            let loc = gl.get_uniform_location(prog, "tex");
            gl.use_program(Some(prog));
            gl.uniform_1_i32(loc.as_ref(), 0);
            let sw = gl.get_uniform_location(prog, "swap_rb");
            let swap = if crate::media::output_is_rgba() { 0 } else { 1 };
            gl.uniform_1_i32(sw.as_ref(), swap);
            gl.use_program(None);
            st.prog = Some(prog);
            st.vbo = Some(vbo);
            st.vao = Some(vao);
        }
        true
    }

    /// 把一张新的 D3D 纹理挂到 GL 纹理上（尺寸变了要重新分配 GL 存储）
    fn attach(
        &self,
        gl: &glow::Context,
        st: &mut State,
        tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        w: u32,
        h: u32,
    ) -> bool {
        let Some(ip) = st.interop.as_ref() else {
            return false;
        };
        if let Some(old) = st.tex.take() {
            ip.release(old);
        }
        let gt = match st.gl_tex {
            Some(t) => t,
            None => match unsafe { gl.create_texture() } {
                Ok(t) => {
                    st.gl_tex = Some(t);
                    t
                }
                Err(_) => return false,
            },
        };
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(gt));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            // 纹理的字节序跟解码器输出的格式走：RGBA 就直接声明 RGBA，不用 shader 补偿
            let fmt = if crate::media::output_is_rgba() {
                glow::RGBA
            } else {
                glow::BGRA
            };
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w as i32,
                h as i32,
                0,
                fmt,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        let raw = gt.0.get();
        st.tex = ip.register(tex, raw);
        st.src = Some((tex.as_raw() as usize, w, h));
        st.tex.is_some()
    }

    /// 在 GL 绘制回调里调用
    pub fn paint(&self, info: egui::PaintCallbackInfo, painter: &eframe::egui_glow::Painter) {
        if self.fail.load(Ordering::Relaxed) {
            return;
        }
        let gl = painter.gl();
        // 跨卡注册会让驱动直接崩（0xC0000005），进场先确认 GL 和 D3D 是同一张卡
        let renderer = unsafe { gl.get_parameter_string(glow::RENDERER) };
        let gl_vendor = crate::media::vendor_of_renderer(&renderer);
        note_vendor(gl_vendor);
        if let Ok(mut g) = GL_NAME.lock()
            && g.as_deref() != Some(renderer.as_str())
        {
            *g = Some(renderer.clone());
        }
        if self.vendor != 0 && gl_vendor != 0 && self.vendor != gl_vendor {
            self.fail.store(true, Ordering::Relaxed);
            return;
        }
        let mut st = match self.state.lock() {
            Ok(s) => s,
            Err(_) => return,
        };
        if st.failed {
            return;
        }
        if st.interop.is_none() {
            match MediaInterop::open(&self.dev.dev) {
                Some(i) => st.interop = Some(i),
                None => {
                    st.failed = true;
                    self.fail.store(true, Ordering::Relaxed);
                    return;
                }
            }
        }
        if st.reset {
            let old = st.tex.take();
            if let (Some(ip), Some(old)) = (st.interop.as_ref(), old) {
                ip.release(old);
            }
            st.src = None;
            st.reset = false;
        }
        if st.prog.is_none() && !self.setup(gl, &mut st) {
            st.failed = true;
            self.fail.store(true, Ordering::Relaxed);
            return;
        }
        let frame = self
            .latest
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|f| (f.texture.clone(), f.w, f.h)));
        let Some((tex, w, h)) = frame else {
            return;
        };
        let key = (tex.as_raw() as usize, w, h);
        if st.src != Some(key) && !self.attach(gl, &mut st, &tex, w, h) {
            st.failed = true;
            self.fail.store(true, Ordering::Relaxed);
            return;
        }
        let Some(ip) = st.interop.as_ref() else {
            return;
        };
        let Some(it) = st.tex.as_ref() else {
            return;
        };
        if !ip.lock(it) {
            return;
        }
        let vp = info.viewport_in_pixels();
        let clip = info.clip_rect_in_pixels();
        let (Some(prog), Some(vao), Some(gt)) = (st.prog, st.vao, st.gl_tex) else {
            ip.unlock(it);
            return;
        };
        // egui_glow 整帧只设一次 viewport，我们改了必须还原，
        // 否则后面的弹幕/文字会被按视频矩形缩放
        let mut prev = [0i32; 4];
        unsafe {
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut prev);
        }
        unsafe {
            gl.viewport(vp.left_px, vp.from_bottom_px, vp.width_px, vp.height_px);
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(
                clip.left_px,
                clip.from_bottom_px,
                clip.width_px,
                clip.height_px,
            );
            gl.disable(glow::BLEND);
            gl.use_program(Some(prog));
            gl.bind_vertex_array(Some(vao));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(gt));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.disable(glow::SCISSOR_TEST);
            // 采样完再放锁：GPU 还在用这张纹理的时候不能解锁
            gl.finish();
            gl.viewport(prev[0], prev[1], prev[2], prev[3]);
        }
        ip.unlock(it);
        self.painted.fetch_add(1, Ordering::Relaxed);
    }
}

/// 本机的 interop 能不能用（要 GL 上下文当前才会准）
#[allow(dead_code)] // 探针示例用
pub fn supported() -> bool {
    interop_available()
}

/// GL 上下文实际落在哪张卡上。第一次画完之后就记住了，选设备照着它来。
static GL_VENDOR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// GL 渲染器的全名（如 `AMD Radeon 780M Graphics`）。设置页拿它告诉用户
/// 「界面现在画在哪张卡上」，排错时也不用再猜。
static GL_NAME: Mutex<Option<String>> = Mutex::new(None);

/// 当前上屏用的显卡名；还没画过第一帧时是空串
pub fn renderer_name() -> String {
    GL_NAME
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default()
}

fn note_vendor(v: u32) {
    if v != 0 {
        let _ = GL_VENDOR.compare_exchange(
            0,
            v,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// 设置页指定的首选显卡厂商号（0 = 跟随显示器）。只在「GL 落在哪张卡还不知道」
/// 时起作用：一旦画过一帧，就以 GL 实际所在的卡为准（跨卡注册会让驱动直接崩）。
static PREF_VENDOR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn set_preferred_vendor(vendor: u32) {
    PREF_VENDOR.store(vendor, std::sync::atomic::Ordering::Relaxed);
}

pub fn preferred_vendor() -> u32 {
    PREF_VENDOR.load(std::sync::atomic::Ordering::Relaxed)
}

/// 进程内共用一份 D3D11 设备，并且**必须和 GL 同一张卡**：
///   1. 已经知道 GL 落在哪张卡 → 就按那个厂商建；对不上时宁可不建（上层退回软解）
///   2. 还不知道 → 有首选显卡就听首选，否则挑接着显示器的卡
pub fn auto_device() -> Option<MediaGpuDevice> {
    use std::sync::Mutex;
    static DEV: Mutex<Option<(u32, MediaGpuDevice)>> = Mutex::new(None);
    let known = GL_VENDOR.load(std::sync::atomic::Ordering::Relaxed);
    let want = if known != 0 {
        known
    } else {
        preferred_vendor()
    };
    let mut guard = DEV.lock().ok()?;
    if let Some((v, d)) = guard.as_ref() {
        if want == 0 || *v == want {
            return Some(d.clone());
        }
        // 已知的卡和 GL 对不上：作废重来
        *guard = None;
    }
    let mut made = if want != 0 {
        crate::media::create_device(want)
    } else {
        crate::media::create_device_by_output()
    };
    // 混合输出下偶尔 EnumOutputs 拿不到，退回按厂商顺序试
    if made.is_none() && want == 0 {
        for v in [0x10DE_u32, 0x1002, 0x8086] {
            if let Some(d) = crate::media::create_device(v) {
                made = Some(d);
                break;
            }
        }
    }
    let d = made?;
    let v = crate::media::vendor_of_device(&d.dev);
    *guard = Some((v, d.clone()));
    Some(d)
}

/// 按 GL 渲染器名字挑 D3D11 设备，保证解码和上屏落在同一张卡上
#[allow(dead_code)] // 探针示例用
pub fn device_for_renderer(renderer: &str) -> Option<MediaGpuDevice> {
    let vendor = crate::media::vendor_of_renderer(renderer);
    crate::media::create_device(vendor)
}
