//! 临时探针：枚举系统里的 Media Foundation 视频解码器（H.264 / HEVC / AV1）。
//!
//! 只读，不改产品代码。目的是确认这台机器到底装了哪几个解码器，
//! 其中 AV1 与 HEVC 依赖系统扩展包，不一定存在。

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, PWSTR};

/// 把驱动返回的宽字符串读成 String
unsafe fn wide(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut v = Vec::with_capacity(128);
    let mut i = 0usize;
    loop {
        let c = unsafe { *p.0.add(i) };
        if c == 0 || i > 4096 {
            break;
        }
        v.push(c);
        i += 1;
    }
    String::from_utf16_lossy(&v)
}

/// 按「输入格式 → NV12」查一遍解码器
fn enumerate(label: &str, subtype: GUID) {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;

    let r = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_ALL,
            Some(&input as *const _),
            Some(&output as *const _),
            &mut list,
            &mut count,
        )
    };
    if let Err(e) = r {
        println!("{label:9} 枚举失败：{e:?}");
        return;
    }
    if count == 0 || list.is_null() {
        println!("{label:9} 0 个 —— 系统里没有这个解码器");
        return;
    }

    println!("{label:9} {count} 个：");
    let items = unsafe { std::slice::from_raw_parts(list, count as usize) };
    for (i, it) in items.iter().enumerate() {
        let Some(a) = it else { continue };
        let mut name = PWSTR::null();
        let mut len = 0u32;
        let mut text = String::from("(无名字)");
        if unsafe { a.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len) }
            .is_ok()
            && !name.is_null()
        {
            text = unsafe { wide(name) };
            unsafe { CoTaskMemFree(Some(name.0 as *const _)) };
        }
        let clsid = unsafe { a.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }
            .map(|g| format!("{g:?}"))
            .unwrap_or_default();
        let hw = unsafe { a.GetUINT32(&MF_TRANSFORM_FLAGS_Attribute) }.unwrap_or(0);
        println!("           [{i}] {text}  clsid={clsid}  flags={hw}");
    }
    unsafe { CoTaskMemFree(Some(list as *const _)) };
}

fn main() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
            println!("MFStartup 失败：{e:?}");
            return;
        }
    }
    println!("=== 系统 Media Foundation 视频解码器（输出 NV12）===");
    enumerate("H.264", MFVideoFormat_H264);
    enumerate("HEVC", MFVideoFormat_HEVC);
    enumerate("HEVC_ES", MFVideoFormat_HEVC_ES);
    enumerate("AV1", MFVideoFormat_AV1);
    unsafe {
        let _ = MFShutdown();
    }
}
