# 混合缩放多屏下窗口不再跳：egui 0.31 / eframe 0.31 的处理方案

> 适用范围：Rust + eframe/egui 0.31 + winit 0.30 的 Windows 桌面程序。
> 本项目（AutoVmafTarget）与 RS录播姬（BililiveRecorder_RustGui）同一技术栈，可直接照做。
> 实测环境：主屏 2560×1600 @200%（dpi=192，工作区 2464×1600），副屏 2560×1600 @100%（dpi=96，工作区 2512×1600），副屏在主屏左侧。

## 一句话结论

**把进程 DPI 感知从 Per-Monitor V2 改成 System Aware（`-2`），并且在创建窗口之前调用。**
跨屏时 Windows 只对已经画好的画面做位图缩放，窗口尺寸与布局寸步不动，窗口不再跳、不再抖。
代价：低缩放的副屏上界面会略虚（按主屏密度渲染后被缩小）。

---

## 一、症状

1. 窗口从 200% 主屏拖到 100% 副屏，整个窗口猛地缩一半（1600×1000 → 803×504），再拖回来又猛涨一倍（1600×1000 → 3194×1993）。
2. 窗口正好压在两屏交界线（x=0）上时，窗口尺寸每 80ms 左右在 1560×1213 ↔ 783×610 之间来回切，位置还会被甩到屏幕上方外面（y=-547），看起来像「鬼闪」。
3. 任何「换屏后把窗口改回原尺寸」的补救都只能让它在闪完之后再弹回来，用户仍然会看到一次剧烈变形。

## 二、根因，分三层

### 第 1 层：winit 在 `WM_DPICHANGED` 里主动改窗口尺寸

`winit-0.30.13/src/platform_impl/windows/event_loop.rs` 处理 `WM_DPICHANGED` 时，**不看系统给的建议矩形，自己算**：

```rust
let new_physical_inner_size = match allow_resize {
    true => old_physical_inner_size
        .to_logical::<f64>(old_scale_factor)
        .to_physical::<u32>(new_scale_factor),
    false => old_physical_inner_size,
};
...
SetWindowPos(window, 0, new_outer_rect.left, new_outer_rect.top,
             new_outer_rect.right - new_outer_rect.left,
             new_outer_rect.bottom - new_outer_rect.top,
             SWP_NOZORDER | SWP_NOACTIVATE);
```

也就是「**逻辑尺寸不变、物理尺寸重算**」：1600 物理 @200% = 800 逻辑点，到 100% 屏上 800 逻辑点 = 800 物理。所以窗口一定缩一半。

顺带说明：`egui-winit-0.31.1` 收到 `ScaleFactorChanged` 时**完全忽略**了 `inner_size_writer`（源码里用 `..` 跳过），所以应用层拿不到那次尺寸覆盖的机会。

### 第 2 层：egui 的像素密度会自动跟随，不需要每帧接管

`egui` 里 `pixels_per_point = zoom_factor × native_pixels_per_point`。跨屏后 `native` 变了（2.0 ↔ 1.0），`zoom_factor`（你的界面缩放）不变，密度自己就跟着变了。

实测：100% 屏上 `native=1.00, ppp=0.70`；200% 屏上 `native=2.00, ppp=1.40`（界面缩放 70%）。**每帧再调一次 `set_pixels_per_point` 是重复接管，纯属给自己加戏。**

### 第 3 层：窗口压在交界线上时 DPI 反复判定

Windows 按窗口所在显示器判定 DPI。窗口边界刚好压在 x=0 时，每隔几十毫秒判定结果就会翻一次，`WM_DPICHANGED` 连发，尺寸就在两档之间死循环。这一层**跟应用代码无关**，任何 Per-Monitor 程序把窗口卡在交界处都会这样（Chrome、VS Code 同理）。

## 三、两条常见的修法，为什么都不行

### 修法 A：换屏后把窗口尺寸改回去（事后纠正）

实测能改回去，但**那一刀已经发生了**：日志里永远是「先 803×504，再 1600×1000」，用户看到的是一次明显收缩再弹回。而且在交界线上反而加剧抖动——纠正逻辑与系统的判定互相触发，尺寸在两档之间反复。

### 修法 B：子类化窗口过程，拦下 winit 那次 `SetWindowPos`

思路是在 `WM_WINDOWPOSCHANGING` 里把 `WINDOWPOS.cx/cy` 改回原值（`SetWindowSubclass` + comctl32）。技术上可行，但实测有两个硬伤：

1. `WM_DPICHANGED` 到达时窗口尺寸**可能已经被缩过**，拿它当基准会把窗口永久锁死在 800×500（我们踩到了，整窗卡住）。
2. 拖动中 winit 会按鼠标在标题栏的比例重算窗口位置，尺寸被拦住而位置照算，会把窗口甩出屏幕（实测被甩到 y=-547）。

结论：想同时做到「尺寸不变」和「位置不乱」，得连位置一起接管，复杂度和回归风险都超出收益。

## 四、最终方案：System Aware

### 4.1 效果

- 跨屏时 `native` 恒定、`ppp` 恒定、窗口尺寸恒定（实测 1560×1213 全程不动）。
- 不再有 `WM_DPICHANGED` 触发的尺寸重算，因此交界线上也不会抖。
- 代价：100% 副屏上界面按 200% 渲染后被系统缩小，字发虚；窗口看起来变小一圈。

### 4.2 代码（可直接复制）

必须在**创建窗口/事件循环之前**调用，且进程级只能设置一次——晚了会被 winit 抢先设成 Per-Monitor V2。

```rust
const DPI_AWARENESS_CONTEXT_SYSTEM_AWARE: isize = -2;   // 系统级
const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4; // 每屏（清晰但跨屏会重排）

#[link(name = "user32")]
unsafe extern "system" {
    fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    fn SetProcessDPIAware() -> i32;
}

#[link(name = "shcore")]
unsafe extern "system" {
    fn SetProcessDpiAwareness(value: i32) -> i32; // 1=系统 2=每屏
}

/// 在 eframe::run_native 之前调用
pub fn enable_awareness() {
    // 想保留「每屏清晰」的可选开关；默认走系统级
    let per_monitor = std::env::var_os("AVT_PER_MONITOR_DPI").is_some();
    unsafe {
        let ctx = if per_monitor {
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
        } else {
            DPI_AWARENESS_CONTEXT_SYSTEM_AWARE
        };
        let a = SetProcessDpiAwarenessContext(ctx);
        // 老系统回退链
        let b = if a == 0 {
            SetProcessDpiAwareness(if per_monitor { 2 } else { 1 })
        } else { 0 };
        if a == 0 && b == 0 {
            // 最终回退：SetProcessDPIAware() 等价于系统级
            SetProcessDPIAware();
        }
    }
}
```

调用位置（`src/bin/gui.rs`）：

```rust
fn main() -> eframe::Result<()> {
    dpi::enable_awareness();          // ← 必须在这里，早于 run_native
    let app = AutoVmafTargetApp::new(/* ... */);
    eframe::run_native("AutoVmafTarget", options, Box::new(|_cc| Ok(Box::new(app))))
}
```

### 4.3 同时要删掉的东西

阶段在 Per-Monitor 时积累的这些逻辑，在 System Aware 下**全是多余的**，留着只会增加误伤面：

1. 每帧重设像素密度：`ctx.set_pixels_per_point(native * ui_zoom)`。只需在启动时设一次（恢复上次的界面缩放）。
2. 跨屏后纠正窗口尺寸（`keep_size` / `keep_wait` / `last_rect` 那一套）。
3. 判断窗口是否跨两块屏、鼠标是否按下这类保护性判断（它们是为「纠正」服务的，纠正没了就一起没）。

界面缩放仍然要保留：启动时 `set_pixels_per_point(native * zoom)` 一次即可，之后 egui 自己会乘 `native`。

## 五、迁移到 RS录播姬的检查清单

1. **查 manifest**：如果 exe 内嵌了带 `<dpiAwareness>PerMonitorV2</dpiAwareness>` 的 manifest，API 调用会失败（进程级已设定）。要么去掉 manifest 里这一项，要么改成 `System`。
2. **查调用时机**：`enable_awareness()` 必须在 `eframe::run_native` / `EventLoop::new` 之前，最好放在 `main` 第一行。
3. **查 winit 是否已抢先设置**：winit 0.30 自己也会设 DPI 感知；只要我们先设成功，它的调用会失败并被忽略（可用 `GetProcessDpiAwareness` 确认级别=1）。
4. **删掉每帧 `set_pixels_per_point`**，只留启动时一次。
5. **删掉跨屏纠尺寸的代码**（如果有）。
6. **保留启动兜底**：窗口比工作区还大、或跑到屏幕外时夹回来。因为窗口几何是持久化的（`inner_size_points` 是逻辑点），换屏后按新密度换算可能得到比屏幕还大的窗口，实测曾出现 3200×2000。
7. **验证**：启动时打印 `GetProcessDpiAwareness`、`GetDpiForWindow`、`GetDpiForSystem`，见下表。

## 六、验证方法

### 6.1 三级打印（启动时）

```text
DPI 感知：模式=系统级 当前级别=1（0=不感知 1=系统 2=每屏） 主屏 dpi=192 系统 dpi=192
```

级别必须是 `1`。如果是 `2`，说明被 winit 或 manifest 抢先设成了每屏。

### 6.2 运行中探针（推荐常备一个环境变量开关）

把以下字段按「值不变就不写」的节奏落到 `%TEMP%\avt_dpi_probe.log`：

```text
t=12.34s native=2.00 ppp=1.40 zoom=0.70 rect=(-2400,100,1600x1000)
```

判断标准：

| 模式 | 跨屏时的 `native` | 跨屏时的 `rect` |
| --- | --- | --- |
| System Aware（本文方案） | 恒定 2.00 | 恒定不变 ✅ |
| Per-Monitor V2 | 2.00 ↔ 1.00 切换 | 803×504 ↔ 3194×1993 反复 |

### 6.3 手工拖动才是准的

用 `SetWindowPos` 程序化搬窗口**不能替代**真实拖动：真实拖动走 `WM_SYSCOMMAND/SC_MOVE`，winit 会按鼠标在标题栏的相对位置重算窗口位置。程序化搬移只能验证尺寸，验证不了「甩出屏幕」。

## 七、取舍表

| 方案 | 跨屏抖动 | 清晰度 | 复杂度 | 建议 |
| --- | --- | --- | --- | --- |
| System Aware（本方案） | 无 | 低缩放副屏略虚 | 极低（一个常量） | 默认 |
| Per-Monitor V2 + 事后纠正 | 有一次明显变形 | 各屏都清晰 | 中，且交界处会抖 | 不推荐 |
| Per-Monitor V2 + 子类化拦截 | 理论无 | 各屏都清晰 | 高，位置/最大化易出问题 | 仅特殊需求 |

## 八、落地记录（两个项目都已应用）

| 项目 | 改动位置 | 切换开关 |
| --- | --- | --- |
| AutoVmafTarget 1.1.2 | `src/dpi.rs::enable_awareness` 默认 `-2`；删除每帧 `set_pixels_per_point`；删掉跨屏纠尺寸的三字段（`last_rect`/`keep_size`/`keep_wait`） | `AVT_PER_MONITOR_DPI=1` 回到每屏清晰 |
| RS录播姬 RustGui 0.7.0 | `src/dpi.rs::enable_awareness` 默认 `-2` | `RS_PER_MONITOR_DPI=1` 回到每屏清晰 |

RS录播姬侧要注意的一点：它的 `shortcuts.rs::sync_zoom` 用 `self.zoom_base`（基准密度）而不是每帧比较 `native`。
系统级感知下 `ctx.pixels_per_point()` 恒定，`(cur - target).abs() <= 0.05` 恒成立，这个函数会自动静默，
**不用删也不用改**——保留它，将来有人切回 `RS_PER_MONITOR_DPI=1` 时还能用。
`fix_window_size`（把窗口拉回设计尺寸）同样保留，它只管启动兜底，不参与跨屏。

## 九、附：本次实测的关键数据（供复现对照）

```text
# Per-Monitor V2，拖到 100% 副屏
t=15.49 native=2.00 ppp=1.40 rect=(-2500,100,1600x1000)
t=15.51 native=1.00 ppp=0.70 rect=(-2500,100, 803x504)   ← winit 按逻辑尺寸砍半
t=15.59 native=1.00 ppp=0.70 rect=(-2500,100,1600x1000)  ← 事后纠正（仍有可见跳动）

# Per-Monitor V2，窗口压在交界线 x=0（x=-781，宽 783）
t=164.52 native=2.00 rect=(-781, 344,1560x1213)
t=164.59 native=1.00 rect=(-783, 344, 783x610)
t=164.69 native=2.00 rect=(-781, 389,1560x1213)
t=164.87 native=2.00 rect=(-781,-547,1560x1213)         ← 位置被甩出屏幕

# System Aware（本方案），同一套拖动
native=2.00 ppp=1.40 rect=(-2400,100,1600x1000)          ← 全程不变
```
