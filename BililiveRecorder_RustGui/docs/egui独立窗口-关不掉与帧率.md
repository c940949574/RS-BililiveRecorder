# 独立播放窗口"点 X 关不掉"：egui 0.31 / eframe 0.31 deferred viewport 的四个坑

> 适用范围：Rust + eframe/egui 0.31 + winit 0.30 的 Windows 桌面程序，使用 `Context::show_viewport_deferred` 开独立窗口。
> 实测环境：RS录播姬 0.7.0，`eframe/egui 0.31`，Windows 11，主屏 2560×1600 @200%。
> 本文所有源码引用均来自本机 `~/.cargo/registry` 下的 `egui-0.31.1` / `eframe-0.31.1`。

## 一句话结论

**子 viewport 的关闭，egui 和 eframe 都不负责，只能由你自己"下一帧别再 show 它"；关闭信号必须用共享的 `Arc<AtomicBool>`，不能用 `ctx.memory`；发 `ViewportCommand::Close` 是空炮而且会引发重绘风暴；最后一定要检查有没有别的业务代码在 `player == None` 时把窗口又补开。**

四个坑里，第 4 个最容易致命——因为它让前三层全部白修，表现和"根本没关掉"一模一样。

---

## 一、症状

1. 点标题栏 X，没有任何反应，窗口继续播。
2. 或者：窗口消失约 2 秒后又自己冒出来，位置和尺寸都回到初始值。
3. 拖动窗口、播放本身一切正常，只有"关闭"这一个动作失效。
4. 排查过程中若按常规写法发 `ViewportCommand::Close`，会看到 CPU 飙升、日志一秒刷几万行、主窗口卡住不刷。

## 二、根因，分四层

### 第 1 层：`ViewportCommand::Close` 对子 viewport 是空炮

`egui-0.31.1/src/viewport.rs:951`：

```rust
/// Request this viewport to be closed.
///
/// For the root viewport, this usually results in the application shutting down.
/// For other viewports, the [`crate::ViewportInfo::close_requested`] flag will be set.
Close,
```

也就是说，对非 root 的 viewport 发 `Close`，**唯一效果是把 `close_requested` 标志再置一次**，不会关窗。

`egui-0.31.1/src/data/input.rs:246`：

```rust
/// If this is not the root viewport,
/// it is up to the user to hide this viewport the next frame.
pub fn close_requested(&self) -> bool {
    self.events.iter().any(|&event| event == ViewportEvent::Close)
}
```

"it is up to the user to hide this viewport the next frame"——语义写得很死：**子窗口的关闭=你自己下一帧不要调用 `show_viewport_deferred`**。

而且在 `eframe-0.31.1` 里搜 `ViewportCommand::Close`，**零命中**。backend 根本没有这个分支，所以那句调用从编译器角度看合法、从行为角度看完全无效。

### 第 2 层：发 Close 会"自己喂自己"，形成重绘风暴

因为 `close_requested` 的实现是"events 里有没有 `ViewportEvent::Close`"，而发 `ViewportCommand::Close` 又会让 egui 往 events 里塞一个 Close——于是：

```
闭包发现 close_requested → 发 Close → events 里又有 Close → 闭包又发现 close_requested → ...
```

实测日志（1 秒内）：

```
总行数: 26145
child 行: 26222      ← 子窗口闭包每秒触发两万多次
main 行: 67          ← 主窗口被饿到几乎不动
```

`request_repaint_of(ROOT)` 跟着每帧调用，主窗口的 message loop 被请求淹没，连清理逻辑都排不上队。**表面上"点了没反应"，实际上主线程已经喘不过气。**

### 第 3 层：`ctx.memory` 在两个 viewport 之间读不到

最初的方案是把"已关闭"写进 `ctx.memory` 的 temp data，主窗口每帧读。实测：

```
'读到关闭标记' 出现次数: 0
```

子窗口写了，主窗口读不到。`Memory.data` 本身是全局 `IdTypeMap`，但 `Memory` 内部持有 `viewport_id` 且 `Context::end_pass` 会 `memory.set_viewport_id(viewport_id)`，两个 viewport 的视图并不共享。

**结论：跨 viewport 传信号，走 `Arc<AtomicBool>` 这种进程内共享内存，不要走 egui 的 memory。**

### 第 4 层（最致命）：业务代码在 `player == None` 时把窗口补开

原代码：

```rust
// room_ops.rs —— 跑在每 2 秒一次的轮询里
if self.player.is_none() && std::env::var_os("RS_AUTO_PLAY").is_some() {
    if let Some(r) = self.rooms.iter().find(|r| r.recording).cloned() {
        self.play_current(&r);
    }
}
```

用户一点 X，`player` 变 `None`；下一轮轮询（≤2 秒）立刻 `play_current`，窗口重建，位置尺寸回到初始值。

**用户看到的是"点了 X 窗口又弹出来"，和"点了 X 没反应"在体感上无法区分。** 前三层全修好，也会被这一层完全掩盖。

修法：加 `auto_play_done: bool`，只自动开一次。

```rust
if !self.auto_play_done
    && self.player.is_none()
    && std::env::var_os("RS_AUTO_PLAY").is_some()
{
    if let Some(r) = self.rooms.iter().find(|r| r.recording).cloned() {
        self.play_current(&r);
        self.auto_play_done = true;
    }
}
```

### 附加坑：窗口刚建时可能带一个假的 `close_requested`

偶发：窗口创建后几百毫秒内 `close_requested` 就是 true，导致"刚打开就自己关掉"。
防护：记录窗口创建时刻，出生后 600ms 内的关闭请求一律不认。

```rust
let close_req = vctx.input(|i| i.viewport().close_requested())
    && born.elapsed() > Duration::from_millis(600);
```

## 三、正确写法

主窗口侧（`App`）：

```rust
// 共享标志：主窗口和播放窗口都持有同一个 Arc
pub(crate) player_close: Arc<AtomicBool>,
pub(crate) player_born: Instant,

fn render_player_viewport(&mut self, ctx: &egui::Context) {
    let Some(p) = self.player.clone() else { return };

    // 收到关闭请求：停播放器 + 置 None。
    // 关键是"下一帧不要再 show"——这才是 egui 语境下的关窗。
    if self.player_close.load(Ordering::Relaxed) {
        ctx.memory_mut(|m| m.data.remove_temp::<bool>(once_id));
        if let Ok(mut g) = p.lock() { g.stop(); }
        self.player = None;
        ctx.request_repaint();
        return;
    }

    let close_flag = self.player_close.clone();
    let born = self.player_born;

    ctx.show_viewport_deferred(
        egui::ViewportId::from_hash_of("rs_player_viewport"),
        builder,
        move |vctx, _class| {
            let close_req = vctx.input(|i| i.viewport().close_requested())
                && born.elapsed() > Duration::from_millis(600);

            let alive = match p_cb.lock() {
                Ok(mut g) => { g.tick(&vctx); g.ui_viewport(&vctx, alpha) }
                Err(_) => false,
            };

            if !alive || close_req {
                // 只通知一次。这里绝不能每帧发 ViewportCommand::Close：
                // 对子 viewport 来说它只会再把 close_requested 置真，自我续命。
                if !close_flag.swap(true, Ordering::Relaxed) {
                    vctx.request_repaint_of(egui::ViewportId::ROOT);
                }
            }
        },
    );
}
```

开新播放器时**必须换一块新牌子**，否则上一场的"已关闭"会立刻把这一场秒杀：

```rust
self.player_close = Arc::new(AtomicBool::new(false));
self.player_born = Instant::now();
```

要点清单：

| 要点 | 做法 |
| --- | --- |
| 关窗靠什么 | 主窗口下一帧不再 `show_viewport_deferred` |
| `ViewportCommand::Close` | 不要发，对子 viewport 无效且自激 |
| 跨 viewport 传信号 | `Arc<AtomicBool>`，不要用 `ctx.memory` |
| 通知主窗口 | `swap(true)` 后只调用一次 `request_repaint_of(ROOT)` |
| 新开播放器 | 重置标志 + 刷新 `born` |
| 出生保护 | 600ms 内忽略 `close_requested` |

## 四、怎么验证（可直接复用的排查手段）

**1) 判断窗口是"被销毁"还是"只是没显示"**

`IsWindow` 返回 false 才是真的销毁；`IsWindowVisible` 为 false 可能只是隐藏。

```powershell
[WinApi]::IsWindow($hwnd)      # False = 真销毁
```

**2) 真实点一下标题栏的 X**（比 `WM_CLOSE` 更接近用户操作）

```powershell
[WinApi]::GetWindowRect($hwnd, [ref]$r)
[WinApi]::SetCursorPos($r.Rr - 22, $r.T + 11)   # 右上角关闭按钮
[WinApi]::mouse_event(0x0002, 0,0,0, [IntPtr]::Zero)  # 左键按下
[WinApi]::mouse_event(0x0004, 0,0,0, [IntPtr]::Zero)  # 左键抬起
```

注意 `SetForegroundWindow` 经常失败，别依赖它；直接按坐标点更可靠。

**3) 确认解码进程是否被真的掐掉**

```powershell
Get-CimInstance Win32_Process -Filter "Name='ffmpeg.exe'" |
  Where-Object { $_.CommandLine -match 'rawvideo' } | Measure-Object
```

**4) 判断"通了"的标志**

日志里应该只有**两行、间隔 1–5ms**：

```
child: 请求关闭 (alive=true close_req=true)
main: 收到关闭请求，停播放器
```

如果出现每秒上万行 → 第 2 层的自我续命没解决。

**5) 关掉后要观察足够久**

轮询周期是 2 秒，至少观察 10–15 秒，确认窗口数和 ffmpeg 进程数一直是 0。只看 1 秒会被"补开"骗过去。

## 五、顺带：帧率写活（输出帧率 = 源真实帧率）

原先写死 60fps，问题：30fps 的源被硬灌成 60，白烧 CPU，进度推进也跟着错。

探测规则：

1. 读 `avg_frame_rate`（直播流更准），为空/无效再退回 `r_frame_rate`；
2. 值 clamp 到 `[1, 120]`，挡住 `1000/1` 这种怪值；
3. 两个都读不到才用 60 兜底——**不能因为探测失败把 60fps 源限成 30**。

```rust
fn parse_ratio(s: &str) -> Option<f64> {
    let (num, den) = match s.trim().split_once('/') {
        Some((n, d)) => (n.parse::<f64>().ok()?, d.parse::<f64>().ok()?),
        None => (s.parse::<f64>().ok()?, 1.0),
    };
    if den <= 0.0 || num <= 0.0 { return None; }
    let v = num / den;
    (MIN_FPS..=MAX_FPS).contains(&v).then_some(v)
}
```

探测到的值必须**三处统一使用**，漏一处就还是错的：

| 位置 | 用途 |
| --- | --- |
| `-vf ...,fps={fps}` | ffmpeg 实际输出帧率 |
| `self.played += 1.0 / fps` | 进度秒数推进 |
| `request_repaint_after(1000/fps)` | 重绘节奏，30fps 不用 16ms 空转 |

实测对照：

```
ffprobe:  r_frame_rate=30/1   avg_frame_rate=30/1
播放器:   -vf scale=1080:1920,fps=30
```

## 六、给下一个人的提醒

- 独立窗口（viewport）和内置窗口（`egui::Window`）在"关闭"上的语义**完全不同**。内置窗口返回 false 就完事；独立窗口必须自己摘掉声明。
- 遇到"点 X 没反应"，先分三问：窗口真的销毁了吗（`IsWindow`）？进程真的死了吗（ffmpeg）？有没有别的代码在补开（grep `play_current` / `is_none()`）？这三问能在 5 分钟内定位到层。
- eframe/egui 的源码在 `~/.cargo/registry/src/*/egui-0.31.1/`，这类"文档没写清"的行为，读源码比试错快得多。
