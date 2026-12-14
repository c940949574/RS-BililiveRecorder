//! 第 2 步探针：Media Foundation 激活解码器 → 绑 D3D11 → 类型协商 → 连续喂帧
//! → 解出画面 → 读纹理像素确认不是黑屏。
//!
//! 跑法：`cargo run --release --example mf_decode_probe`

#![allow(non_snake_case)]
#![allow(unused)]
#![allow(dead_code, unused_imports)] // 这些文件用 #[path] 把 src 整个编进来，未用到的分支不算问题
#[path = "../src/media/mod.rs"]
mod media;

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::path::Path;
use std::time::Instant;

use windows::Win32::Foundation::{FALSE, TRUE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, Interface};

const PATH_AVC: &str = r"D:\temp\rstest\avc.flv";
const PATH_HEVC: &str = r"D:\temp\rstest\hevc.flv";
const PATH_AV1: &str = r"D:\temp\rstest\av1_1080p60.mp4";
const NEED_MORE: u32 = 0xC00D_6D72;
const STREAM_CHANGE: u32 = 0xC00D_6D61;
const NOT_ACCEPTING: u32 = 0xC00D_36B5;

fn build_device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
    let f: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    for i in 0..8u32 {
        let ad = match unsafe { f.EnumAdapters1(i) } {
            Ok(a) => a,
            Err(_) => break,
        };
        let d = unsafe { ad.GetDesc1() }.ok()?;
        let name = String::from_utf16_lossy(
            &d.Description
                .iter()
                .take_while(|c| **c != 0)
                .copied()
                .collect::<Vec<u16>>(),
        );
        if d.VendorId == 0x10DE {
            println!("  选卡：{name}");
            let flags = D3D11_CREATE_DEVICE_FLAG(
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 | D3D11_CREATE_DEVICE_BGRA_SUPPORT.0,
            );
            let ad_g: windows::Win32::Graphics::Dxgi::IDXGIAdapter = ad.cast().ok()?;
            let mut d3d = None;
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
                    Some(&mut d3d),
                    Some(&mut fl),
                    Some(&mut ctx),
                )
            }
            .ok()?;
            return match (d3d, ctx) {
                (Some(a), Some(b)) => {
                    // MF 会在自己的线程上用同一个 device 解码，
                    // 必须开多线程保护，否则跨线程用同一个 immediate context 会死锁
                    if let Ok(mt) = a.cast::<ID3D11Multithread>() {
                        let was = unsafe { mt.SetMultithreadProtected(TRUE) };
                        println!("  多线程保护：已开（原状态 {}）", was.as_bool());
                    } else {
                        println!("  ⚠ 拿不到 ID3D11Multithread");
                    }
                    Some((a, b))
                }
                _ => None,
            };
        }
    }
    None
}

fn find_activate(subtype: GUID) -> Option<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let output = MFT_REGISTER_TYPE_INFO {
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

/// GPU 自检：自己建一张纹理清成红色再读回，确认 device/context 本身健康
fn gpu_self_test(dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> bool {
    let d = D3D11_TEXTURE2D_DESC {
        Width: 64,
        Height: 64,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    if unsafe { dev.CreateTexture2D(&d, None, Some(&mut tex)) }.is_err() {
        println!("  自检：建纹理失败");
        return false;
    }
    let Some(tex) = tex else { return false };
    let mut rtv: Option<ID3D11RenderTargetView> = None;
    if unsafe { dev.CreateRenderTargetView(&tex, None, Some(&mut rtv)) }.is_err() {
        println!("  自检：建 RTV 失败");
        return false;
    }
    let Some(rtv) = rtv else { return false };
    unsafe {
        ctx.ClearRenderTargetView(&rtv, &[1.0, 0.0, 0.0, 1.0]);
        ctx.Flush();
    }

    let mut sd = d;
    sd.Usage = D3D11_USAGE_STAGING;
    sd.BindFlags = 0;
    sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    let mut st: Option<ID3D11Texture2D> = None;
    if unsafe { dev.CreateTexture2D(&sd, None, Some(&mut st)) }.is_err() {
        println!("  自检：建 staging 失败");
        return false;
    }
    let Some(st) = st else { return false };
    let tr: ID3D11Resource = tex.cast().unwrap();
    let sr: ID3D11Resource = st.cast().unwrap();
    unsafe { ctx.CopyResource(&sr, &tr) };
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    if unsafe { ctx.Map(&sr, 0, D3D11_MAP_READ, 0, Some(&mut m)) }.is_err() {
        println!("  自检：Map 失败");
        return false;
    }
    let p = m.pData as *const u8;
    let px = unsafe { [*p, *p.add(1), *p.add(2), *p.add(3)] };
    unsafe { ctx.Unmap(&sr, 0) };
    println!("  自检：像素 = {px:?}（期望 [0,0,255,255] 红色 BGRA）");
    px[2] > 200 && px[0] < 50
}

/// 把 MFT 输出的 DXGI 纹理拷到 staging，抽样 Y 平面看亮度
fn read_pixels(dev: &ID3D11Device, ctx: &ID3D11DeviceContext, buf: &IMFMediaBuffer, label: &str) {
    let dx: IMFDXGIBuffer = match unsafe { buf.cast() } {
        Ok(v) => v,
        Err(e) => {
            println!("  ✗ 不是 DXGI 缓冲：{e:?}");
            return;
        }
    };
    let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
    if let Err(e) = unsafe { dx.GetResource(&ID3D11Texture2D::IID, &mut raw) } {
        println!("  ✗ GetResource 失败：{e:?}");
        return;
    }
    let Some(tex) = (unsafe { ID3D11Texture2D::from_raw_borrowed(&raw) }) else {
        println!("  ✗ 转纹理失败");
        return;
    };
    // 解码器给的是纹理数组，当前帧在某个切片里，必须按切片拷
    let sub = unsafe { dx.GetSubresourceIndex() }.unwrap_or(0);
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    println!(
        "  ✅ 拿到纹理 {}x{} format={:?} 数组{}层 当前切片{} | Usage={:?} Bind={} CPU={} Misc=0x{:X}",
        desc.Width,
        desc.Height,
        desc.Format,
        desc.ArraySize,
        sub,
        desc.Usage,
        desc.BindFlags,
        desc.CPUAccessFlags,
        desc.MiscFlags
    );

    // 解码器输出的纹理带 BIND_DECODER，部分驱动不允许直接拷到 staging，
    // 必须经 VideoProcessor 转成 BGRA 再读回。这也正是上屏要走的同一条路。
    let vd: ID3D11VideoDevice = match unsafe { dev.cast() } {
        Ok(v) => v,
        Err(e) => {
            println!("  ✗ 拿不到 ID3D11VideoDevice：{e:?}");
            return;
        }
    };
    let vc: ID3D11VideoContext = match unsafe { ctx.cast() } {
        Ok(v) => v,
        Err(e) => {
            println!("  ✗ 拿不到 ID3D11VideoContext：{e:?}");
            return;
        }
    };

    let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        InputWidth: desc.Width,
        InputHeight: desc.Height,
        OutputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        OutputWidth: desc.Width,
        OutputHeight: desc.Height,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    };
    let en = match unsafe { vd.CreateVideoProcessorEnumerator(&content) } {
        Ok(v) => v,
        Err(e) => {
            println!("  ✗ 建 VP 枚举器失败：{e:?}");
            return;
        }
    };
    let vp = match unsafe { vd.CreateVideoProcessor(&en, 0) } {
        Ok(v) => v,
        Err(e) => {
            println!("  ✗ 建 VideoProcessor 失败：{e:?}");
            return;
        }
    };
    println!("  [1] VideoProcessor 就绪");

    let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
        FourCC: 0,
        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPIV {
                MipSlice: 0,
                ArraySlice: sub,
            },
        },
    };
    let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
    if let Err(e) = unsafe { vd.CreateVideoProcessorInputView(tex, &en, &ivd, Some(&mut in_view)) }
    {
        println!("  ✗ 建输入视图失败：{e:?}");
        return;
    }
    let Some(in_view) = in_view else {
        println!("  ✗ 输入视图为空");
        return;
    };

    let out_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut bgra: Option<ID3D11Texture2D> = None;
    if let Err(e) = unsafe { dev.CreateTexture2D(&out_desc, None, Some(&mut bgra)) } {
        println!("  ✗ 建 BGRA 目标纹理失败：{e:?}");
        return;
    }
    let Some(bgra) = bgra else { return };

    let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
    if let Err(e) =
        unsafe { vd.CreateVideoProcessorOutputView(&bgra, &en, &ovd, Some(&mut out_view)) }
    {
        println!("  ✗ 建输出视图失败：{e:?}");
        return;
    }
    let Some(out_view) = out_view else { return };
    println!("  [2] 输入/输出视图就绪（切片 {sub} → BGRA）");

    let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
        Enable: TRUE,
        OutputIndex: 0,
        InputFrameOrField: 0,
        PastFrames: 0,
        FutureFrames: 0,
        ppPastSurfaces: std::ptr::null_mut(),
        pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
        ppFutureSurfaces: std::ptr::null_mut(),
        ppPastSurfacesRight: std::ptr::null_mut(),
        pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
        ppFutureSurfacesRight: std::ptr::null_mut(),
    };
    unsafe {
        vc.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        vc.VideoProcessorSetOutputTargetRect(&vp, FALSE, None);
        vc.VideoProcessorSetStreamSourceRect(&vp, 0, FALSE, None);
    }
    if let Err(e) =
        unsafe { vc.VideoProcessorBlt(&vp, &out_view, 0, std::slice::from_mut(&mut stream)) }
    {
        println!("  ✗ VideoProcessorBlt 失败：{e:?}");
        return;
    }
    println!("  [3] Blt 完成（NV12→BGRA）");

    let st_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    if let Err(e) = unsafe { dev.CreateTexture2D(&st_desc, None, Some(&mut staging)) } {
        println!("  ✗ 建 staging 失败：{e:?}");
        return;
    }
    let Some(st) = staging else { return };
    let bgra_r: ID3D11Resource = match unsafe { bgra.cast() } {
        Ok(v) => v,
        Err(_) => return,
    };
    let st_r: ID3D11Resource = match unsafe { st.cast() } {
        Ok(v) => v,
        Err(_) => return,
    };
    unsafe { ctx.CopyResource(&st_r, &bgra_r) };

    let mut map = D3D11_MAPPED_SUBRESOURCE::default();
    if let Err(e) = unsafe { ctx.Map(&st_r, 0, D3D11_MAP_READ, 0, Some(&mut map)) } {
        println!("  ✗ Map 失败：{e:?}");
        return;
    }
    println!("  [4] Map 成功 pitch={}", map.RowPitch);
    if map.pData.is_null() {
        println!("  ✗ Map 回来是空指针");
        unsafe { ctx.Unmap(&st_r, 0) };
        return;
    }
    let row_pitch = map.RowPitch as usize;
    let ptr = map.pData as *const u8;
    let mut sum = 0u64;
    let mut nz = 0usize;
    let mut count = 0usize;
    for y in (0..desc.Height as usize).step_by(8) {
        for x in (0..desc.Width as usize).step_by(8) {
            let v = unsafe { *ptr.add(y * row_pitch + x) };
            sum += v as u64;
            if v > 16 {
                nz += 1;
            }
            count += 1;
        }
    }
    unsafe { ctx.Unmap(&st_r, 0) };
    let avg = if count > 0 { sum / count as u64 } else { 0 };
    println!(
        "  BGRA 抽样 {count} 点：平均色值 {avg}，非黑点 {:.0}%",
        nz as f64 / count.max(1) as f64 * 100.0
    );
    if avg > 20 {
        println!("  ✅ {label} 纹理里确实有画面");
    } else {
        println!("  ⚠ {label} 偏黑");
    }
}

/// 造一个带时间戳的输入样本
fn mk_sample(fr: &[u8], ts: i64, dur: i64) -> Option<IMFSample> {
    let buf = unsafe { MFCreateMemoryBuffer(fr.len() as u32) }.ok()?;
    let mut ptr: *mut u8 = std::ptr::null_mut();
    unsafe { buf.Lock(&mut ptr, None, None) }.ok()?;
    unsafe { std::ptr::copy_nonoverlapping(fr.as_ptr(), ptr, fr.len()) };
    unsafe { buf.Unlock() }.ok()?;
    unsafe { buf.SetCurrentLength(fr.len() as u32) }.ok()?;
    let s = unsafe { MFCreateSample() }.ok()?;
    unsafe { s.AddBuffer(&buf) }.ok()?;
    unsafe { s.SetSampleTime(ts) }.ok()?;
    unsafe { s.SetSampleDuration(dur) }.ok()?;
    Some(s)
}

/// 取一次输出：Ok(Some)=出图，Ok(None)=要更多输入，Err=真错误
fn pump(tr: &IMFTransform, provides: bool) -> Result<Option<IMFSample>, (u32, String)> {
    let mut status = 0u32;
    for _ in 0..8 {
        let mut data = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            ..Default::default()
        };
        if provides {
            data.pSample = ManuallyDrop::new(None);
        } else {
            let outs = unsafe { MFCreateSample() }.unwrap();
            let ph = unsafe { MFCreateMemoryBuffer(1) }.unwrap();
            unsafe { outs.AddBuffer(&ph) }.ok();
            data.pSample = ManuallyDrop::new(Some(outs));
        }
        match unsafe { tr.ProcessOutput(0, std::slice::from_mut(&mut data), &mut status) } {
            Ok(()) => return Ok(unsafe { ManuallyDrop::take(&mut data.pSample) }),
            Err(e) => {
                let code = e.code().0 as u32;
                if code == NEED_MORE {
                    return Ok(None);
                }
                if code == STREAM_CHANGE {
                    match unsafe { tr.GetOutputAvailableType(0, 0) } {
                        Ok(t) => match unsafe { tr.SetOutputType(0, &t, 0) } {
                            Ok(()) => {
                                println!("  [格式变化] 输出类型已重设，继续取");
                                continue;
                            }
                            Err(e) => {
                                return Err((e.code().0 as u32, format!("重设输出类型失败 {e:?}")));
                            }
                        },
                        Err(e) => return Err((e.code().0 as u32, format!("取可用类型失败 {e:?}"))),
                    }
                }
                return Err((code, format!("{e:?}")));
            }
        }
    }
    Ok(None)
}

fn pct(v: &[f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let i = (((v.len() - 1) as f64) * p).round() as usize;
    v[i]
}

fn run(
    label: &str,
    subtypes: &[GUID],
    w: u32,
    h: u32,
    fps: u32,
    frames: &[Vec<u8>],
    seeks: &[(f64, usize)],
    seq: Option<&[u8]>,
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
) -> bool {
    println!("\n===== {label}（{w}x{h}@{fps}，{} 帧）=====", frames.len());
    let mut tr: Option<IMFTransform> = None;
    for st in subtypes {
        let Some(act) = find_activate(*st) else {
            continue;
        };
        let Ok(t) = (unsafe { act.ActivateObject::<IMFTransform>() }) else {
            continue;
        };
        // 低延迟：不然解码器会攒满一整个 GOP 才吐帧
        if let Ok(a) = unsafe { t.GetAttributes() } {
            let _ = unsafe { a.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
        let it = unsafe { MFCreateMediaType() }.unwrap();
        let ok = (|| -> windows::core::Result<()> {
            unsafe {
                it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                it.SetGUID(&MF_MT_SUBTYPE, st)?;
                it.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
                it.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
                it.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                if let Some(ps) = seq {
                    it.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, ps)?;
                }
                t.SetInputType(0, &it, 0)?;
            }
            Ok(())
        })();
        if ok.is_err() {
            continue;
        }
        tr = Some(t);
        break;
    }
    let Some(tr) = tr else {
        println!("  没有可用解码器 / 输入类型被拒");
        return false;
    };

    let mut token = 0u32;
    let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
    if let Err(e) = unsafe { MFCreateDXGIDeviceManager(&mut token, &mut mgr_opt) } {
        println!("  建 DXGI 管理器失败：{e:?}");
        return false;
    }
    let Some(mgr) = mgr_opt else { return false };
    if let Err(e) = unsafe { mgr.ResetDevice(dev, token) } {
        println!("  ResetDevice 失败：{e:?}");
        return false;
    }
    if let Err(e) = unsafe { tr.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize) }
    {
        println!("  SET_D3D_MANAGER 失败：{e:?}");
        return false;
    }

    let mut picked: Option<IMFMediaType> = None;
    for i in 0..8u32 {
        let Ok(t) = (unsafe { tr.GetOutputAvailableType(0, i) }) else {
            break;
        };
        let st = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok();
        println!("  可用输出类型 #{i}：{st:?}");
        if st == Some(MFVideoFormat_NV12) && picked.is_none() {
            picked = Some(t);
        }
    }
    let Some(outt) = picked else {
        println!("  没有 NV12 输出");
        return false;
    };
    if let Err(e) = unsafe { tr.SetOutputType(0, &outt, 0) } {
        println!("  SetOutputType 失败：{e:?}");
        return false;
    }
    let provides = match unsafe { tr.GetOutputStreamInfo(0) } {
        Ok(i) => i.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
        Err(_) => false,
    };
    // 异步解码器必须靠事件驱动，先确认它是不是
    match unsafe { tr.GetAttributes() } {
        Ok(a) => {
            let r = unsafe { a.GetUINT32(&MF_TRANSFORM_ASYNC) };
            println!("  异步属性读取：{r:?}");
            if let Ok(1) = r {
                let _ = unsafe { a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
                println!("  已解锁异步");
            }
        }
        Err(e) => println!("  无法取属性表：{e:?}"),
    }
    let _ = unsafe { tr.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) };
    let _ = unsafe { tr.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) };

    // ---------- 全量播放 ----------
    let fdur = 10_000_000 / fps.max(1) as i64;
    let mut pending: VecDeque<Instant> = VecDeque::new();
    let mut lat: Vec<f64> = Vec::new();
    let mut outs = 0usize;
    let mut last: Option<IMFSample> = None;
    let t_all = Instant::now();

    for (i, fr) in frames.iter().enumerate() {
        let Some(sample) = mk_sample(fr, i as i64 * fdur, fdur) else {
            break;
        };
        // 解码器输入队列会满，满了先排空输出再重试送入
        let mut tries = 0;
        loop {
            match unsafe { tr.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                Err(e) => {
                    let code = e.code().0 as u32;
                    if code == NOT_ACCEPTING && tries < 64 {
                        tries += 1;
                        let mut drained = false;
                        let mut last_err = String::from("无");
                        loop {
                            match pump(&tr, provides) {
                                Ok(Some(s)) => {
                                    if let Some(t0) = pending.pop_front() {
                                        lat.push(t0.elapsed().as_secs_f64() * 1000.0);
                                    }
                                    outs += 1;
                                    last = Some(s);
                                    drained = true;
                                }
                                Ok(None) => {
                                    last_err = String::from("NEED_MORE_INPUT");
                                    break;
                                }
                                Err((c, m)) => {
                                    last_err = format!("0x{c:08X} {m}");
                                    break;
                                }
                            }
                        }
                        if !drained {
                            // H.264 这条路：输入槽要等解码作业完成才释放，短等后重试
                            let mut d2 = false;
                            for _ in 0..32 {
                                unsafe { ctx.Flush() };
                                std::thread::sleep(std::time::Duration::from_millis(2));
                                let mut got = false;
                                loop {
                                    match pump(&tr, provides) {
                                        Ok(Some(s)) => {
                                            if let Some(t0) = pending.pop_front() {
                                                lat.push(t0.elapsed().as_secs_f64() * 1000.0);
                                            }
                                            outs += 1;
                                            last = Some(s);
                                            got = true;
                                        }
                                        Ok(None) => break,
                                        Err(_) => break,
                                    }
                                }
                                if got {
                                    d2 = true;
                                    break;
                                }
                            }
                            if d2 {
                                continue;
                            }
                            // 查探：是不是解码器深度缓冲，只有 DRAIN 才吐
                            let _ = unsafe { tr.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) };
                            let mut n_drain = 0usize;
                            loop {
                                match pump(&tr, provides) {
                                    Ok(Some(_)) => n_drain += 1,
                                    _ => break,
                                }
                            }
                            println!("   第 {i} 帧：队列满取不出输出，DRAIN 后吐出 {n_drain} 帧");
                            return false;
                        }
                        continue;
                    }
                    println!("   第 {i} 帧送入失败 0x{code:08X}：{e:?}");
                    return false;
                }
            }
        }
        pending.push_back(Instant::now());
        match pump(&tr, provides) {
            Ok(Some(s)) => {
                if let Some(t0) = pending.pop_front() {
                    lat.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
                outs += 1;
                last = Some(s);
            }
            Ok(None) => {}
            Err((code, msg)) => {
                println!("   第 {i} 帧取输出失败 0x{code:08X} {msg}");
                break;
            }
        }
    }
    loop {
        match pump(&tr, provides) {
            Ok(Some(s)) => {
                if let Some(t0) = pending.pop_front() {
                    lat.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
                outs += 1;
                last = Some(s);
            }
            _ => break,
        }
    }
    let wall = t_all.elapsed().as_secs_f64();
    if lat.is_empty() {
        println!("   一帧都没解出来");
        return false;
    }
    let mut v = lat.clone();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean: f64 = lat.iter().sum::<f64>() / lat.len() as f64;
    println!(
        "   解出 {outs} 帧 / 喂 {} 帧，墙钟 {wall:.2}s → {:.1} 帧/秒",
        frames.len(),
        outs as f64 / wall
    );
    println!(
        "   单帧延迟 平均 {mean:.2}ms  p50 {:.2}  p95 {:.2}  p99 {:.2}  最差 {:.2}",
        pct(&v, 0.50),
        pct(&v, 0.95),
        pct(&v, 0.99),
        v[v.len() - 1]
    );
    let budget = 1000.0 / fps as f64;
    println!("   预算是 {budget:.2}ms/帧 → 余量 {:.2} 倍", budget / mean);
    if let Some(s) = last
        && let Ok(b) = unsafe { s.GetBufferByIndex(0) }
    {
        read_pixels(dev, ctx, &b, label);
    }

    // ---------- 跳转测试 ----------
    if !seeks.is_empty() {
        println!("   --- 跳转测试（flush 后从关键帧重喂）---");
        for (sec, idx) in seeks {
            let _ = unsafe { tr.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
            pending.clear();
            let t0 = Instant::now();
            let mut first_ms: Option<f64> = None;
            let mut fed_n = 0usize;
            let mut k = *idx;
            while k < frames.len() && fed_n < 60 {
                let Some(sample) = mk_sample(&frames[k], k as i64 * fdur, fdur) else {
                    break;
                };
                let mut tries = 0;
                loop {
                    match unsafe { tr.ProcessInput(0, &sample, 0) } {
                        Ok(()) => break,
                        Err(e) => {
                            let code = e.code().0 as u32;
                            if code == NOT_ACCEPTING && tries < 64 {
                                tries += 1;
                                while pump(&tr, provides).map(|o| o.is_some()).unwrap_or(false) {}
                                continue;
                            }
                            break;
                        }
                    }
                }
                fed_n += 1;
                k += 1;
                if let Ok(Some(_)) = pump(&tr, provides)
                    && first_ms.is_none()
                {
                    first_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                }
            }
            let total = t0.elapsed().as_secs_f64() * 1000.0;
            match first_ms {
                Some(ms) => println!(
                    "     跳到 {sec:>4.0}s（关键帧 #{idx}）：首帧 {ms:.1} ms，{fed_n} 帧共 {total:.1} ms → {:.1} 帧/秒",
                    fed_n as f64 / (total / 1000.0).max(0.001)
                ),
                None => println!("     跳到 {sec:>4.0}s（关键帧 #{idx}）：{fed_n} 帧内没出画面"),
            }
        }
    }
    true
}

fn main() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
            println!("MFStartup 失败：{e:?}");
            return;
        }
    }
    println!("=== 建设备 ===");
    let Some((dev, ctx)) = build_device() else {
        println!("建 D3D11 设备失败");
        return;
    };
    println!("=== GPU 自检 ===");
    if gpu_self_test(&dev, &ctx) {
        println!("  自检通过");
    } else {
        println!("  自检未通过，后续结果不可信");
    }

    let seek_secs = [5.0f64, 25.0, 45.0, 60.0, 90.0];

    let mut avc = Vec::new();
    let mut avc_seeks: Vec<(f64, usize)> = Vec::new();
    let mut avc_ps: Option<Vec<u8>> = None;
    if let Ok(f) = media::load(Path::new(PATH_AVC)) {
        avc_ps = Some(f.data[..f.frames[0].range.start].to_vec());
        let first_end = f.frames[0].range.end;
        avc.push(f.data[..first_end].to_vec());
        for i in 1..f.frames.len() {
            avc.push(f.data[f.frames[i].range.clone()].to_vec());
        }
        for s in seek_secs {
            avc_seeks.push((s, f.keyframe_at(s)));
        }
        println!("H.264 素材：{} 帧 / {:.1}s", avc.len(), f.duration);
    }

    let mut hevc = Vec::new();
    let mut hevc_seeks: Vec<(f64, usize)> = Vec::new();
    let mut hevc_ps: Option<Vec<u8>> = None;
    if let Ok(f) = media::load(Path::new(PATH_HEVC)) {
        hevc_ps = Some(f.data[..f.frames[0].range.start].to_vec());
        let first_end = f.frames[0].range.end;
        hevc.push(f.data[..first_end].to_vec());
        for i in 1..f.frames.len() {
            hevc.push(f.data[f.frames[i].range.clone()].to_vec());
        }
        for s in seek_secs {
            hevc_seeks.push((s, f.keyframe_at(s)));
        }
        println!("HEVC 素材：{} 帧 / {:.1}s", hevc.len(), f.duration);
    }

    let mut av1 = Vec::new();
    let mut av1_seeks: Vec<(f64, usize)> = Vec::new();
    if let Ok(mut mp) = media::MediaMp4Stream::open(Path::new(PATH_AV1)) {
        loop {
            match mp.poll() {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        for i in 0..mp.frames.len() {
            if let Ok(d) = mp.read_frame(i) {
                av1.push(d);
            }
        }
        for s in seek_secs {
            av1_seeks.push((s, mp.keyframe_at(s)));
        }
        println!("AV1 素材：{} 帧", av1.len());
    }

    if !avc.is_empty() {
        run(
            "H.264",
            &[MFVideoFormat_H264],
            1920,
            1080,
            60,
            &avc,
            &avc_seeks,
            avc_ps.as_deref(),
            &dev,
            &ctx,
        );
    }
    if !hevc.is_empty() {
        run(
            "HEVC",
            &[MFVideoFormat_HEVC_ES, MFVideoFormat_HEVC],
            1920,
            1080,
            60,
            &hevc,
            &hevc_seeks,
            hevc_ps.as_deref(),
            &dev,
            &ctx,
        );
    }
    if !av1.is_empty() {
        run(
            "AV1",
            &[MFVideoFormat_AV1],
            1920,
            1080,
            60,
            &av1,
            &av1_seeks,
            None,
            &dev,
            &ctx,
        );
    }

    unsafe {
        let _ = MFShutdown();
    }
}
