//! Windows 显示缩放（DPI）相关的系统交互。
//!
//! 单独成文件的目的：main.rs 只留两行调用，以后要调 DPI 策略、
//! 换窗口初始尺寸公式，都只动这里，不碰主文件。
//!
//! 关键事实（本机实测）：
//! - 不声明 DPI 感知时，Windows 把进程当 96dpi 的「虚拟机」：
//!   winit 报 scale_factor = 1.0，egui 按 1:1 画完再被系统位图拉伸，
//!   高缩放下字是糊的，也拿不到真实倍数。
//! - 声明 Per-Monitor V2 之后，`GetDpiForMonitor(EFFECTIVE)` 才是
//!   用户设置的真实缩放（144 = 150%，192 = 200%）。
//! - **默认不再用 Per-Monitor V2**，改用系统级感知（`-2`）。原因：混合缩放
//!   （例如主屏 200%、副屏 100%）下，winit 在 `WM_DPICHANGED` 里会按
//!   「逻辑尺寸不变」重算窗口大小并 `SetWindowPos`，跨屏时窗口必然猛缩/猛涨；
//!   窗口压在屏交界线上时判定还会反复，尺寸成倍来回跳。
//!   系统级感知下 Windows 只做位图拉伸，窗口尺寸与布局全程不动，代价是低缩放
//!   副屏上界面略虚。设 `RS_PER_MONITOR_DPI=1` 可切回每屏清晰渲染。
//! - 注意 `GetDeviceCaps(LOGPIXELSX)` / `GetDpiForSystem()` 只反映
//!   **主显示器**的缩放，副屏单独设过缩放时不会体现，判断「这块屏多少」
//!   要用 `GetDpiForMonitor`（系统级感知下这个值也不再变化）。

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    /// 系统级感知：所有屏按主屏密度渲染，跨屏交给 Windows 位图缩放。
    /// 代价是低缩放副屏上界面略虚，好处是换屏时窗口尺寸寸步不动、绝不抽。
    const DPI_AWARENESS_CONTEXT_SYSTEM_AWARE: isize = -2;
    const MDT_EFFECTIVE_DPI: i32 = 0;
    const LOGPIXELSX: i32 = 88;
    const SPI_GETWORKAREA: u32 = 0x0030;
    /// SetWindowPos 标志：不改位置、不改层级、不激活
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetCurrentProcessId() -> u32;
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
        fn SetProcessDPIAware() -> i32;
        fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
        fn GetDpiForSystem() -> u32;
        fn GetDpiForWindow(hwnd: *mut c_void) -> u32;
        fn SystemParametersInfoW(action: u32, param: u32, data: *mut c_void, win_ini: u32) -> i32;
        fn EnumDisplayMonitors(
            hdc: *mut c_void,
            clip: *mut Rect,
            cb: MonitorProc,
            data: isize,
        ) -> i32;
        fn GetMonitorInfoW(monitor: *mut c_void, info: *mut MonitorInfo) -> i32;
        fn EnumWindows(
            cb: unsafe extern "system" fn(*mut c_void, isize) -> i32,
            data: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: *mut c_void) -> i32;
        fn GetWindowRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
        fn SetWindowPos(
            hwnd: *mut c_void,
            after: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetDeviceCaps(hdc: *mut c_void, index: i32) -> i32;
    }

    #[link(name = "shcore")]
    unsafe extern "system" {
        fn SetProcessDpiAwareness(value: i32) -> i32;
        fn GetDpiForMonitor(monitor: *mut c_void, dpi_type: i32, x: *mut u32, y: *mut u32) -> i32;
        fn GetProcessDpiAwareness(process: *mut c_void, value: *mut i32) -> i32;
    }

    type MonitorProc = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut Rect, isize) -> i32;

    #[repr(C)]
    struct MonitorInfo {
        size: u32,
        monitor: Rect,
        work: Rect,
        flags: u32,
    }

    /// 让进程按 Per-Monitor V2 做 DPI 感知；老系统逐级回退。
    pub fn enable_awareness() {
        // 默认走系统级：混合缩放（200% 主屏 + 100% 副屏）下，Per-Monitor V2 会让
        // winit 在 WM_DPICHANGED 里按「逻辑尺寸不变」重算窗口大小，跨屏必抽；
        // 窗口压在屏交界线上时还会反复判定，尺寸成倍来回跳。
        // 设 RS_PER_MONITOR_DPI=1 可切回每屏清晰渲染（代价：跨屏会重排窗口）。
        let per_monitor = std::env::var_os("RS_PER_MONITOR_DPI").is_some();
        unsafe {
            let ctx = if per_monitor {
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
            } else {
                DPI_AWARENESS_CONTEXT_SYSTEM_AWARE
            };
            let a = SetProcessDpiAwarenessContext(ctx);
            // PROCESS_DPI_AWARE：2=每屏 1=系统
            let b = if a == 0 {
                SetProcessDpiAwareness(if per_monitor { 2 } else { 1 })
            } else {
                0
            };
            let c = if a == 0 && b != 0 {
                SetProcessDPIAware()
            } else {
                0
            };
            if std::env::var_os("RS_DPI_DEBUG").is_some() {
                let mut aware = -1i32;
                let hr = GetProcessDpiAwareness(GetCurrentProcess(), &mut aware);
                eprintln!(
                    "DPI 感知：模式={} 设置 pmlv2={a} shcore={b} legacy={c}；当前级别={aware}（hr={hr}，0=不感知 1=系统 2=每屏）\
                     主屏 dpi={} 系统 dpi={}",
                    if per_monitor {
                        "每屏（清晰，跨屏会重排）"
                    } else {
                        "系统级（跨屏不动，副屏略虚）"
                    },
                    dpi_of_primary(),
                    GetDpiForSystem()
                );
            }
        }
    }

    /// 主显示器当前生效的 DPI（96 = 100%，144 = 150%）。
    fn dpi_of_primary() -> i32 {
        unsafe {
            let hdc = GetDC(std::ptr::null_mut());
            if hdc.is_null() {
                return 96;
            }
            let d = GetDeviceCaps(hdc, LOGPIXELSX);
            ReleaseDC(std::ptr::null_mut(), hdc);
            if d > 0 { d } else { 96 }
        }
    }

    /// 系统（主显示器）缩放倍数，1.0 = 100%。
    pub fn system_scale() -> f32 {
        let dpi = dpi_of_primary();
        (dpi as f32 / 96.0).clamp(0.5, 4.0)
    }

    /// 某块窗口所在显示器的缩放倍数（Per-Monitor 感知下才准）。
    #[allow(dead_code)]
    pub fn scale_of_monitor(monitor: *mut c_void) -> f32 {
        unsafe {
            let (mut x, mut y) = (0u32, 0u32);
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) != 0 || x == 0 {
                return system_scale();
            }
            (x as f32 / 96.0).clamp(0.5, 4.0)
        }
    }

    /// 窗口所在显示器的缩放；hwnd 为空时退回主屏。
    #[allow(dead_code)]
    pub fn scale_of_window(hwnd: *mut c_void) -> f32 {
        unsafe {
            if hwnd.is_null() {
                return system_scale();
            }
            let d = GetDpiForWindow(hwnd);
            if d == 0 {
                system_scale()
            } else {
                (d as f32 / 96.0).clamp(0.5, 4.0)
            }
        }
    }

    /// 枚举所有显示器的 (工作区宽, 工作区高, 缩放倍数)，调试/日志用。
    #[allow(dead_code)]
    pub fn list_monitors() -> Vec<(i32, i32, f32)> {
        unsafe extern "system" fn cb(
            monitor: *mut c_void,
            _hdc: *mut c_void,
            _clip: *mut Rect,
            data: isize,
        ) -> i32 {
            unsafe {
                let out = &mut *(data as *mut Vec<(i32, i32, f32)>);
                let mut info = MonitorInfo {
                    size: std::mem::size_of::<MonitorInfo>() as u32,
                    monitor: Rect::default(),
                    work: Rect::default(),
                    flags: 0,
                };
                if GetMonitorInfoW(monitor, &mut info) != 0 {
                    let (mut x, mut y) = (0u32, 0u32);
                    let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
                    let scale = if x == 0 { 1.0 } else { x as f32 / 96.0 };
                    out.push((
                        info.work.right - info.work.left,
                        info.work.bottom - info.work.top,
                        scale,
                    ));
                }
                1
            }
        }
        let mut out: Vec<(i32, i32, f32)> = Vec::new();
        unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                cb,
                &mut out as *mut _ as isize,
            );
        }
        out
    }

    /// 用 Win32 直接把主窗口改成指定的**物理**像素尺寸。
    /// eframe 的 `ViewportCommand::InnerSize` 在高缩放下会按系统密度再换算一次，
    /// 实测请求 1134 点只得到 1512 像素（应为 2268），所以这里绕开它自己来。
    pub fn resize_main_window(w_px: i32, h_px: i32) -> bool {
        unsafe extern "system" fn cb(hwnd: *mut c_void, data: isize) -> i32 {
            unsafe {
                let out = &mut *(data as *mut (*mut c_void, i32));
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, &mut pid);
                if pid != GetCurrentProcessId() || IsWindowVisible(hwnd) == 0 {
                    return 1;
                }
                let mut r = Rect::default();
                if GetWindowRect(hwnd, &mut r) == 0 {
                    return 1;
                }
                let area = (r.right - r.left) * (r.bottom - r.top);
                if area > out.1 {
                    out.0 = hwnd;
                    out.1 = area;
                }
                1
            }
        }

        let mut best: (*mut c_void, i32) = (std::ptr::null_mut(), 0);
        unsafe {
            EnumWindows(cb, &mut best as *mut _ as isize);
            if best.0.is_null() {
                return false;
            }
            SetWindowPos(
                best.0,
                std::ptr::null_mut(),
                0,
                0,
                w_px,
                h_px,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            ) != 0
        }
    }

    /// 初始窗口尺寸（逻辑像素）：主屏工作区的 85%，按「系统缩放 × 界面缩放」换算，
    /// 再用工作区的 92% 兜底，保证窗口不会比屏幕还大（200% 系统 + 150% 界面时很容易超）。
    pub fn initial_inner_size(ui_zoom: f32) -> [f32; 2] {
        let scale = (system_scale() * ui_zoom.clamp(0.7, 2.0)).clamp(0.5, 8.0);
        unsafe {
            let mut r = Rect::default();
            let ok =
                SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut Rect as *mut c_void, 0);
            if ok == 0 {
                return [1100.0, 720.0];
            }
            let pw = (r.right - r.left) as f32;
            let ph = (r.bottom - r.top) as f32;
            let fit_w = (pw * 0.92 / scale).max(560.0);
            let fit_h = (ph * 0.92 / scale).max(420.0);
            let w = (pw / scale * 0.85).clamp(880.0, 1280.0).min(fit_w);
            let h = (ph / scale * 0.85).clamp(540.0, 900.0).min(fit_h);
            [w, h]
        }
    }
}

#[cfg(windows)]
pub use imp::{enable_awareness, initial_inner_size, resize_main_window, system_scale};

#[cfg(not(windows))]
pub fn resize_main_window(_w: i32, _h: i32) -> bool {
    false
}

#[cfg(not(windows))]
pub fn enable_awareness() {}

#[cfg(not(windows))]
pub fn system_scale() -> f32 {
    1.0
}

#[cfg(not(windows))]
pub fn initial_inner_size() -> [f32; 2] {
    [1100.0, 720.0]
}
