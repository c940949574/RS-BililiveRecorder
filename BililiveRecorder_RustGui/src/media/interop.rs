//! 把 D3D11 纹理直接当 GL 纹理用（`WGL_NV_DX_interop2`）。
//!
//! 画面从 D3D 解码器到屏幕全程不经过内存拷贝：D3D 写纹理，GL 直接采样同一块显存。
//!
//! 两条硬约束：
//! 1. 所有方法都必须在 **GL context 当前所在的那个线程** 上调用；
//! 2. D3D11 设备必须和 GL 落在同一块显卡上，跨卡注册必失败。

use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::core::Interface;

/// GL 纹理目标：二维纹理
pub const GL_TEXTURE_2D: u32 = 0x0DE1;

/// 注册时申请的访问权限：GL 读写、D3D 读写
const WGL_ACCESS_READ_WRITE_NV: u32 = 0x0001;

type PfnOpenDevice = unsafe extern "system" fn(*mut c_void) -> *mut c_void;
type PfnCloseDevice = unsafe extern "system" fn(*mut c_void) -> i32;
type PfnRegisterObject =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32) -> *mut c_void;
type PfnUnregisterObject = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
type PfnLockObjects = unsafe extern "system" fn(*mut c_void, i32, *const *mut c_void) -> i32;
type PfnUnlockObjects = unsafe extern "system" fn(*mut c_void, i32, *const *mut c_void) -> i32;

#[link(name = "opengl32")]
unsafe extern "system" {
    fn wglGetProcAddress(name: *const u8) -> *const c_void;
}

unsafe fn proc_addr(name: &str) -> *const c_void {
    let mut buf = name.as_bytes().to_vec();
    buf.push(0);
    unsafe { wglGetProcAddress(buf.as_ptr()) }
}

/// 驱动是否提供 NV 的 DX 互操作扩展（要在 GL context 当前时问才有意义）
pub fn available() -> bool {
    !unsafe { proc_addr("wglDXOpenDeviceNV") }.is_null()
        && !unsafe { proc_addr("wglDXRegisterObjectNV") }.is_null()
        && !unsafe { proc_addr("wglDXLockObjectsNV") }.is_null()
}

/// 给外部用的别名（`interop` 模块本身不对 crate 外暴露）
#[allow(dead_code)] // 探针示例用它判断本机能不能零拷贝
pub fn interop_available() -> bool {
    available()
}

/// 互操作设备：一条 D3D11 设备对应一个，进程内建一次就够。
pub struct MediaInterop {
    dev: *mut c_void,
    f_close: PfnCloseDevice,
    f_reg: PfnRegisterObject,
    f_unreg: PfnUnregisterObject,
    f_lock: PfnLockObjects,
    f_unlock: PfnUnlockObjects,
}

/// 已注册的纹理：D3D 和 GL 共享的同一块显存。
pub struct MediaInteropTex {
    obj: *mut c_void,
}

// GL 调用本身是渲染线程串行的，句柄跨线程搬运不会并发访问。
// 这里放开约束只是为了让上层能把它塞进 egui 的绘制回调里。
unsafe impl Send for MediaInterop {}
unsafe impl Sync for MediaInterop {}
unsafe impl Send for MediaInteropTex {}
unsafe impl Sync for MediaInteropTex {}

impl MediaInterop {
    /// 打开互操作设备。**调用线程必须已经 current 了一个 GL context。**
    pub fn open(device: &ID3D11Device) -> Option<Self> {
        if !available() {
            return None;
        }
        let (p_open, p_close, p_reg, p_unreg, p_lock, p_unlock) = unsafe {
            (
                proc_addr("wglDXOpenDeviceNV"),
                proc_addr("wglDXCloseDeviceNV"),
                proc_addr("wglDXRegisterObjectNV"),
                proc_addr("wglDXUnregisterObjectNV"),
                proc_addr("wglDXLockObjectsNV"),
                proc_addr("wglDXUnlockObjectsNV"),
            )
        };
        if p_open.is_null() || p_reg.is_null() || p_lock.is_null() || p_unlock.is_null() {
            return None;
        }
        let f_open: PfnOpenDevice = unsafe { std::mem::transmute(p_open) };
        let dev = unsafe { f_open(device.as_raw()) };
        if dev.is_null() {
            return None;
        }
        Some(Self {
            dev,
            f_close: unsafe { std::mem::transmute(p_close) },
            f_reg: unsafe { std::mem::transmute(p_reg) },
            f_unreg: unsafe { std::mem::transmute(p_unreg) },
            f_lock: unsafe { std::mem::transmute(p_lock) },
            f_unlock: unsafe { std::mem::transmute(p_unlock) },
        })
    }

    /// 把一张 BGRA 的 D3D11 纹理挂到已有的 GL 纹理号上。
    /// 纹理必须带 `D3D11_RESOURCE_MISC_SHARED*`，格式必须是 BGRA/RGBA 一类。
    pub fn register(&self, tex: &ID3D11Texture2D, gl_tex: u32) -> Option<MediaInteropTex> {
        let obj = unsafe {
            (self.f_reg)(
                self.dev,
                tex.as_raw(),
                gl_tex,
                GL_TEXTURE_2D,
                WGL_ACCESS_READ_WRITE_NV,
            )
        };
        if obj.is_null() {
            None
        } else {
            Some(MediaInteropTex { obj })
        }
    }

    /// 上锁：锁住期间 GL 才能采样这块纹理
    pub fn lock(&self, t: &MediaInteropTex) -> bool {
        let objs = [t.obj];
        unsafe { (self.f_lock)(self.dev, 1, objs.as_ptr()) != 0 }
    }

    pub fn unlock(&self, t: &MediaInteropTex) -> bool {
        let objs = [t.obj];
        unsafe { (self.f_unlock)(self.dev, 1, objs.as_ptr()) != 0 }
    }

    /// 注销纹理（必须先于设备关闭）
    pub fn release(&self, t: MediaInteropTex) {
        unsafe { (self.f_unreg)(self.dev, t.obj) };
    }
}

impl Drop for MediaInterop {
    fn drop(&mut self) {
        unsafe { (self.f_close)(self.dev) };
    }
}
