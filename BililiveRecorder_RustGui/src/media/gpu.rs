//! 用 Media Foundation 做 GPU 硬解，再把 NV12 转成 BGRA 交给 interop 上屏。
//!
//! 这条路的三个关键点（都是踩过坑才定下来的）：
//! 1. 解码器纹理带 `BIND_DECODER`，不能直接拷出来，必须经 VideoProcessor 转换；
//! 2. 输出样本必须让解码器自己分配（`MFT_OUTPUT_STREAM_PROVIDES_SAMPLES`），
//!    硬塞自建样本会被判 `E_INVALIDARG`；
//! 3. 不开 `MF_LOW_LATENCY` 的话解码器会攒满一个 GOP 才吐帧，播放就是“卡一秒走一秒”。

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{FALSE, TRUE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_DECODER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_RESOURCE_MISC_SHARED, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIKeyedMutex,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFTransform, MF_LOW_LATENCY,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_SUBTYPE, MF_VERSION, MFCreateDXGIDeviceManager,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE,
    MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, Interface};

use super::MediaCodec;

/// 解码器还要喂更多输入
const NEED_MORE: u32 = 0xC00D_6D72;
/// 解码器要求重新协商输出格式
const STREAM_CHANGE: u32 = 0xC00D_6D61;
/// 输入队列已满，得先排空输出
const NOT_ACCEPTING: u32 = 0xC00D_36B5;

/// 一块 D3D11 设备 + 上下文，进程内共用一份。
#[derive(Clone)]
pub struct MediaGpuDevice {
    pub dev: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
}

// D3D11 设备本身是自由线程的（已开 SetMultithreadProtected），
// 解码线程和上屏线程共用一份没有问题。
unsafe impl Send for MediaGpuDevice {}
unsafe impl Sync for MediaGpuDevice {}

/// 解出来的一帧：BGRA 纹理，显存里的同一块东西可以直接给 GL 采样。
pub struct MediaGpuFrame {
    pub texture: ID3D11Texture2D,
    pub w: u32,
    pub h: u32,
}

// 纹理句柄从解码线程递给上屏线程，只搬引用、不并发访问。
unsafe impl Send for MediaGpuFrame {}

/// 按厂商号建 D3D11 设备。`vendor` 取 GL_RENDERER 里的厂商标识，
/// 后台线程进 COM 用。MF 的对象要求调用线程初始化过 COM，
/// 主线程被 winit 占成 STA，解码线程只能自己开 MTA。
pub fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// 只有和 GL 同卡，后面 interop 才注册得上去。
pub fn create_device(vendor: u32) -> Option<MediaGpuDevice> {
    init_runtime();
    let f: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    for i in 0..8u32 {
        let ad = match unsafe { f.EnumAdapters1(i) } {
            Ok(a) => a,
            Err(_) => break,
        };
        let d = match unsafe { ad.GetDesc1() } {
            Ok(d) => d,
            Err(_) => continue,
        };
        if d.VendorId != vendor {
            continue;
        }
        if let Some(g) = make_device(&ad) {
            return Some(g);
        }
    }
    None
}

/// 挑「接着显示器」的那张卡。
/// 混合输出（核显驱动屏幕）时 GL 上下文就落在这张卡上，跟着它选才不会跨卡注册。
pub fn create_device_by_output() -> Option<MediaGpuDevice> {
    init_runtime();
    let f: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    for i in 0..8u32 {
        let ad = match unsafe { f.EnumAdapters1(i) } {
            Ok(a) => a,
            Err(_) => break,
        };
        // EnumOutputs(0) 成功 = 这块卡上有显示输出
        if unsafe { ad.EnumOutputs(0) }.is_err() {
            continue;
        }
        if let Some(g) = make_device(&ad) {
            return Some(g);
        }
    }
    None
}

/// 从设备反查厂商号，用来和 GL_RENDERER 比对
pub fn vendor_of_device(dev: &ID3D11Device) -> u32 {
    unsafe {
        let Ok(dx) = dev.cast::<IDXGIDevice>() else {
            return 0;
        };
        let Ok(ad) = dx.GetAdapter() else {
            return 0;
        };
        match ad.GetDesc() {
            Ok(d) => d.VendorId,
            Err(_) => 0,
        }
    }
}

fn init_runtime() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // 必须调：不启动 MF 运行时，解码器只能吐出预分配的那十几张表面就卡住
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    }
}

fn make_device(ad: &IDXGIAdapter1) -> Option<MediaGpuDevice> {
    let ad_g: IDXGIAdapter = ad.cast().ok()?;
    let flags = D3D11_CREATE_DEVICE_FLAG(
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 | D3D11_CREATE_DEVICE_BGRA_SUPPORT.0,
    );
    let mut dev = None;
    let mut fl = D3D_FEATURE_LEVEL_11_0;
    let mut ctx = None;
    unsafe {
        D3D11CreateDevice(
            &ad_g,
            D3D_DRIVER_TYPE_UNKNOWN,
            None,
            flags,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            7,
            Some(&mut dev),
            Some(&mut fl),
            Some(&mut ctx),
        )
    }
    .ok()?;
    let (dev, ctx) = match (dev, ctx) {
        (Some(a), Some(b)) => (a, b),
        _ => return None,
    };
    // MF 在自己的线程上用同一个 immediate context，不开这个会死锁
    if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(TRUE);
        }
    }
    Some(MediaGpuDevice { dev, ctx })
}

/// 从 GL_RENDERER 字符串推厂商号。**必须在 GL context 当前时调用。**
pub fn vendor_of_renderer(s: &str) -> u32 {
    if s.contains("NVIDIA") {
        0x10DE
    } else if s.contains("AMD") || s.contains("Radeon") || s.contains("ATI") {
        0x1002
    } else if s.contains("Intel") {
        0x8086
    } else {
        0
    }
}

fn find_activate(subtype: GUID) -> Option<IMFActivate> {
    let input = windows::Win32::Media::MediaFoundation::MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let output = windows::Win32::Media::MediaFoundation::MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_ALL,
            Some(&input as *const _),
            Some(&output as *const _),
            &mut list,
            &mut n,
        )
    }
    .ok()?;
    if n == 0 || list.is_null() {
        return None;
    }
    let items = unsafe { std::slice::from_raw_parts(list, n as usize) };
    let first = items[0].clone();
    unsafe { CoTaskMemFree(Some(list as *const _)) };
    first
}

fn subtype_of(codec: MediaCodec) -> GUID {
    match codec {
        MediaCodec::Avc => MFVideoFormat_H264,
        MediaCodec::Hevc => MFVideoFormat_HEVC,
        MediaCodec::Av1 => MFVideoFormat_AV1,
    }
}

/// 排障用：设了 RS_GPU_DEBUG 才打印，正式跑一分钱开销都没有
fn dbg_gpu(msg: impl std::fmt::Display) {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("RS_GPU_DEBUG").is_some()) {
        eprintln!("[gpu] {msg}");
    }
}

fn mk_sample(
    data: &[u8],
    ts: i64,
    dur: i64,
) -> Option<windows::Win32::Media::MediaFoundation::IMFSample> {
    let buf = unsafe { MFCreateMemoryBuffer(data.len() as u32) }.ok()?;
    let mut ptr: *mut u8 = std::ptr::null_mut();
    unsafe { buf.Lock(&mut ptr, None, None) }.ok()?;
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len()) };
    unsafe { buf.Unlock() }.ok()?;
    unsafe { buf.SetCurrentLength(data.len() as u32) }.ok()?;
    let s = unsafe { MFCreateSample() }.ok()?;
    unsafe { s.AddBuffer(&buf) }.ok()?;
    unsafe { s.SetSampleTime(ts) }.ok()?;
    unsafe { s.SetSampleDuration(dur) }.ok()?;
    Some(s)
}

/// 硬解 + 转 BGRA。一个实例对应一种格式的一条解码流水线。
pub struct MediaGpuDecoder {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    tr: IMFTransform,
    /// 必须一直活着：解码器靠它分配输出表面，提前放掉会让表面池用尽后卡死
    #[allow(dead_code)] // 故意只持有不解引用，删了会崩
    mgr: IMFDXGIDeviceManager,
    provides: bool,
    vd: ID3D11VideoDevice,
    vc: ID3D11VideoContext,
    en: Option<ID3D11VideoProcessorEnumerator>,
    vp: Option<ID3D11VideoProcessor>,
    out: Option<ID3D11Texture2D>,
    out_mtx: Option<IDXGIKeyedMutex>,
    out_view: Option<ID3D11VideoProcessorOutputView>,
    /// 自己的 NV12 中转纹理：解码器那层先拷到这里，再交给转换器
    nv12: Option<ID3D11Texture2D>,
    /// 中转纹理的输入视图，尺寸不变就一直复用
    in_view: Option<ID3D11VideoProcessorInputView>,
    size: (u32, u32),
    fps: u32,
}

#[allow(dead_code)] // size/drain/flush/end_of_stream 是给探针与测试用的
impl MediaGpuDecoder {
    /// `w`/`h` 是显示尺寸，`seq` 是参数集（H.264/HEVC 需要，AV1 给 `None`）
    pub fn new(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        codec: MediaCodec,
        w: u32,
        h: u32,
        fps: u32,
        seq: Option<&[u8]>,
    ) -> Option<Self> {
        let subtype = subtype_of(codec);
        let act = find_activate(subtype)?;
        let tr: IMFTransform = unsafe { act.ActivateObject() }.ok()?;

        // 低延迟：不设的话会攒满一个 GOP 才吐帧。设置页关掉它只为排错对比。
        if let Ok(a) = unsafe { tr.GetAttributes() } {
            let _ = unsafe { a.SetUINT32(&MF_LOW_LATENCY, u32::from(low_latency())) };
        }

        let it = unsafe { MFCreateMediaType() }.ok()?;
        unsafe {
            it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
            it.SetGUID(&MF_MT_SUBTYPE, &subtype).ok()?;
            it.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)
                .ok()?;
            it.SetUINT64(&MF_MT_FRAME_RATE, ((fps.max(1) as u64) << 32) | 1)
                .ok()?;
            it.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .ok()?;
            if let Some(ps) = seq {
                it.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, ps).ok()?;
            }
            tr.SetInputType(0, &it, 0).ok()?;
        }

        // 绑 D3D11：解码器直接在显卡上出 NV12
        let mut token = 0u32;
        let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut mgr_opt) }.ok()?;
        let mgr = mgr_opt?;
        unsafe { mgr.ResetDevice(dev, token) }.ok()?;
        unsafe { tr.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize) }.ok()?;

        // 协商出 NV12
        let mut picked: Option<IMFMediaType> = None;
        for i in 0..8u32 {
            let Ok(t) = (unsafe { tr.GetOutputAvailableType(0, i) }) else {
                break;
            };
            if unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
                picked = Some(t);
                break;
            }
        }
        let outt = picked?;
        unsafe { tr.SetOutputType(0, &outt, 0) }.ok()?;

        let provides = match unsafe { tr.GetOutputStreamInfo(0) } {
            Ok(i) => i.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
            Err(_) => false,
        };
        let _ = unsafe { tr.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) };
        let _ = unsafe { tr.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) };

        let vd: ID3D11VideoDevice = dev.cast().ok()?;
        let vc: ID3D11VideoContext = ctx.cast().ok()?;

        Some(Self {
            dev: dev.clone(),
            ctx: ctx.clone(),
            tr,
            mgr,
            provides,
            vd,
            vc,
            en: None,
            vp: None,
            out: None,
            out_mtx: None,
            out_view: None,
            nv12: None,
            in_view: None,
            size: (w, h),
            fps: fps.max(1),
        })
    }

    /// 显示尺寸（按解码器实际输出对齐后的值更新）
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// 送一帧进去，顺手取一帧出来。返回 `None` 表示这一帧还没解出来。
    pub fn decode(&mut self, data: &[u8], pts: i64, dur: i64) -> Option<MediaGpuFrame> {
        let Some(sample) = mk_sample(data, pts, dur) else {
            dbg_gpu(format!("取样失败：{} 字节 pts={pts}", data.len()));
            return None;
        };
        let mut tries = 0;
        loop {
            match unsafe { self.tr.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                Err(e) => {
                    // 输入队列满：先排空输出再重试
                    if e.code().0 as u32 == NOT_ACCEPTING && tries < 8 {
                        tries += 1;
                        while self.pump_inner().is_some() {}
                        continue;
                    }
                    dbg_gpu(format!(
                        "ProcessInput 失败：0x{:08X} {e}",
                        e.code().0 as u32
                    ));
                    return None;
                }
            }
        }
        self.pump_inner()
    }

    /// 只排空、不喂新帧（seek 之后把尾巴捞干净）
    pub fn drain(&mut self) -> Vec<MediaGpuFrame> {
        let mut v = Vec::new();
        while let Some(f) = self.pump_inner() {
            v.push(f);
        }
        v
    }

    /// 清空解码器内部状态，seek 用
    pub fn flush(&mut self) {
        let _ = unsafe { self.tr.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
    }

    /// 告诉解码器“这条流到此为止”，把内部缓冲全部压出来
    pub fn end_of_stream(&mut self) -> Vec<MediaGpuFrame> {
        let _ = unsafe { self.tr.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) };
        self.drain()
    }

    fn pump_inner(&mut self) -> Option<MediaGpuFrame> {
        for _ in 0..4 {
            let mut data = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                ..Default::default()
            };
            if self.provides {
                data.pSample = ManuallyDrop::new(None);
            } else {
                let outs = unsafe { MFCreateSample() }.ok()?;
                let ph = unsafe { MFCreateMemoryBuffer(1) }.ok()?;
                unsafe { outs.AddBuffer(&ph) }.ok()?;
                data.pSample = ManuallyDrop::new(Some(outs));
            }
            let mut status = 0u32;
            match unsafe {
                self.tr
                    .ProcessOutput(0, std::slice::from_mut(&mut data), &mut status)
            } {
                Ok(()) => {
                    let sample = unsafe { ManuallyDrop::take(&mut data.pSample) };
                    let Some(sample) = sample else {
                        dbg_gpu("输出 Ok 但没有 sample");
                        return None;
                    };
                    let f = self.to_bgra(&sample);
                    if f.is_none() {
                        dbg_gpu("to_bgra 失败");
                    }
                    return f;
                }
                Err(e) => {
                    let code = e.code().0 as u32;
                    if code == NEED_MORE {
                        return None;
                    }
                    if code == STREAM_CHANGE
                        && let Ok(t) = unsafe { self.tr.GetOutputAvailableType(0, 0) }
                    {
                        dbg_gpu("输出类型变化，重设后继续");
                        let _ = unsafe { self.tr.SetOutputType(0, &t, 0) };
                        continue;
                    }
                    dbg_gpu(format!("ProcessOutput 失败：0x{code:08X} {e}"));
                    return None;
                }
            }
        }
        None
    }

    /// 把解码器给的 NV12 纹理经 VideoProcessor 转成 BGRA
    fn to_bgra(
        &mut self,
        sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    ) -> Option<MediaGpuFrame> {
        let buf = unsafe { sample.GetBufferByIndex(0) }.ok()?;
        let dx: IMFDXGIBuffer = buf.cast().ok()?;
        let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
        unsafe { dx.GetResource(&ID3D11Texture2D::IID, &mut raw) }.ok()?;
        // GetResource 交出来的引用是“已 AddRef”的，必须由我们接管并释放。
        // 用 from_raw_borrowed 会让这帧的纹理引用永远回不去，解码器转到第 14 帧就停。
        let tex: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(raw) };
        let sub = unsafe { dx.GetSubresourceIndex() }.unwrap_or(0);

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let (w, h) = (desc.Width, desc.Height);
        if self.out.is_none() || self.size != (w, h) {
            self.build_pipeline(w, h)?;
        }
        let (w, h) = self.size;

        // 先把解码器纹理的这一层拷到我们自己的 NV12 纹理上。
        // 直接在解码器纹理上建输入视图会让它那十几张循环纹理回不去，
        // 输入视图也就没法复用；拷一份之后视图和纹理都稳定了。
        let own_nv12 = self.nv12.clone()?;
        let dst: ID3D11Resource = own_nv12.cast().ok()?;
        let src: ID3D11Resource = tex.cast().ok()?;
        unsafe {
            self.ctx
                .CopySubresourceRegion(&dst, 0, 0, 0, 0, &src, sub, None);
        }
        let in_view = self.in_view.clone()?;
        let vp = self.vp.clone()?;
        let out_view = self.out_view.clone()?;
        let out = self.out.clone()?;

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(in_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };

        // 输出纹理是共享的，GL 那头也要用，先占住再写
        if let Some(m) = &self.out_mtx {
            let _ = unsafe { m.AcquireSync(0, 2000) };
        }
        unsafe {
            self.vc.VideoProcessorSetStreamFrameFormat(
                &vp,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.vc.VideoProcessorSetOutputTargetRect(&vp, FALSE, None);
            self.vc
                .VideoProcessorSetStreamSourceRect(&vp, 0, FALSE, None);
        }
        let r = unsafe {
            self.vc
                .VideoProcessorBlt(&vp, &out_view, 0, std::slice::from_mut(&mut stream))
        };
        // 关键：pInputSurface 是 ManuallyDrop，不手动放掉就等于每帧泄漏一个引用
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        unsafe { self.ctx.Flush() };
        if let Some(m) = &self.out_mtx {
            let _ = unsafe { m.ReleaseSync(0) };
        }
        r.ok()?;

        Some(MediaGpuFrame { texture: out, w, h })
    }

    fn build_pipeline(&mut self, w: u32, h: u32) -> Option<()> {
        self.in_view = None;
        self.nv12 = None;
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            InputWidth: w,
            InputHeight: h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            OutputWidth: w,
            OutputHeight: h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let en = unsafe { self.vd.CreateVideoProcessorEnumerator(&content) }.ok()?;
        let vp = unsafe { self.vd.CreateVideoProcessor(&en, 0) }.ok()?;

        // 色彩必须显式指定，否则 VideoProcessor 默认按 BT.601 + 16-235 解释输入。
        // B 站直播是 BT.709，用 601 的矩阵去解 709 的色度就会偏色（蓝绿发闷、红色发暗）。
        // 输出统一成 RGB 全范围，GL 那边直接当 0-255 的纹理采样。
        // 矩阵按分辨率猜：<=576 行按 SD 走 BT.601，其余按 BT.709（B 站 720p/1080p 都是 709）。
        // 结构体是位域：bit0-1 Usage、bit2 RGB_Range、bit3 YCbCr_Matrix、bit4 xvYCC。
        let matrix: u32 = if h <= 576 { 0 } else { 1 };
        unsafe {
            let cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: matrix << 3,
            };
            self.vc.VideoProcessorSetStreamColorSpace(&vp, 0, &cs);
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: 1 << 2, // 输出 0-255 全范围
            };
            self.vc.VideoProcessorSetOutputColorSpace(&vp, &out_cs);
        }

        // 共享纹理：GL 要能读到。用普通 SHARED 而不是 SHARED_KEYEDMUTEX——
        // 后者和 VideoProcessorBlt 一起用会在第 4 帧左右卡死（AcquireSync 拿不到锁）。
        // D3D 写完 Flush、GL 侧采样前 glFinish，同一条 GPU 命令队列，顺序是够的。
        //
        // 格式优先 R8G8B8A8：内存字节序就是 R,G,B,A，和 GL 的 RGBA8 逐字节对得上。
        // 这样不管驱动是按声明格式采样（AMD）还是直接当字节数组（NVIDIA），结果都一样，
        // 不用在 shader 里猜着换通道。驱动不支持时才退回 BGRA + shader 交换。
        let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut made: Option<(ID3D11Texture2D, ID3D11VideoProcessorOutputView, bool)> = None;
        for (fmt, rgba) in [
            (DXGI_FORMAT_R8G8B8A8_UNORM, true),
            (DXGI_FORMAT_B8G8R8A8_UNORM, false),
        ] {
            let d = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
            };
            let mut t: Option<ID3D11Texture2D> = None;
            if unsafe { self.dev.CreateTexture2D(&d, None, Some(&mut t)) }.is_err() {
                continue;
            }
            let Some(t) = t else { continue };
            let mut v: Option<ID3D11VideoProcessorOutputView> = None;
            if unsafe {
                self.vd
                    .CreateVideoProcessorOutputView(&t, &en, &ovd, Some(&mut v))
            }
            .is_err()
            {
                continue;
            }
            let Some(v) = v else { continue };
            made = Some((t, v, rgba));
            break;
        }
        let (out, ov, rgba_out) = made?;
        OUTPUT_RGBA.store(rgba_out, std::sync::atomic::Ordering::Relaxed);

        // 自己的 NV12 中转纹理 + 它的输入视图（尺寸不变就一直用这一份）
        let nd = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // NV12 做 VideoProcessor 的输入，纹理必须带 BIND_DECODER，
            // 只给 SHADER_RESOURCE 会被判 E_INVALIDARG。
            BindFlags: D3D11_BIND_DECODER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut nv12: Option<ID3D11Texture2D> = None;
        unsafe { self.dev.CreateTexture2D(&nd, None, Some(&mut nv12)) }.ok()?;
        let nv12 = nv12?;
        let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut iv: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.vd
                .CreateVideoProcessorInputView(&nv12, &en, &ivd, Some(&mut iv))
        }
        .ok()?;

        self.en = Some(en);
        self.vp = Some(vp);
        self.out = Some(out);
        self.out_mtx = None;
        self.out_view = Some(ov);
        self.nv12 = Some(nv12);
        self.in_view = Some(iv?);
        self.size = (w, h);
        Some(())
    }
}

/// 上屏纹理是不是 R8G8B8A8（内存序 = RGBA，GL 直接采样就对）。
/// false 表示驱动不支持 RGBA 输出、退回了 B8G8R8A8，这时 shader 要自己换通道。
static OUTPUT_RGBA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn output_is_rgba() -> bool {
    OUTPUT_RGBA.load(std::sync::atomic::Ordering::Relaxed)
}

/// 这个格式在当前机器上到底有没有 MF 解码器
pub fn has_decoder(codec: MediaCodec) -> bool {
    // 还没播过任何片子时 MF 运行时可能没起来，直接枚举会一律返回空
    init_runtime();
    find_activate(subtype_of(codec)).is_some()
}

/// 低延迟解码（`MF_LOW_LATENCY`）。默认开；关掉时解码器要攒够一批才吐帧，
/// 只适合排错对比。改动只影响之后新建的解码器（下一次起播/拖动）。
static LOW_LATENCY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_low_latency(on: bool) {
    LOW_LATENCY.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn low_latency() -> bool {
    LOW_LATENCY.load(std::sync::atomic::Ordering::Relaxed)
}

/// 列出 DXGI 看到的所有显卡（名称 / 厂商号 / 独立显存）。只给诊断报告用。
pub fn adapter_list() -> Vec<String> {
    init_runtime();
    let mut out = Vec::new();
    let f: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(f) => f,
        Err(_) => return out,
    };
    for i in 0..8u32 {
        let Ok(ad) = (unsafe { f.EnumAdapters1(i) }) else {
            break;
        };
        let Ok(d) = (unsafe { ad.GetDesc1() }) else {
            continue;
        };
        let len = d
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(d.Description.len());
        let name = String::from_utf16_lossy(&d.Description[..len]);
        out.push(format!(
            "{name}（厂商 0x{:04X}，独立显存 {} MB）",
            d.VendorId,
            d.DedicatedVideoMemory / (1024 * 1024)
        ));
    }
    out
}
