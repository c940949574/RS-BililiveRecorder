# RS 系列 Rust + egui 桌面工具开发经验

> 来源：RS 录播姬（BililiveRecorder 的 Rust + egui 重写版，0.6.x）在 Windows 高 DPI、界面缩放、快捷键、录制核心集成、测试重写过程中踩过的坑。
> 用法：新开 RS 项目时当作 checklist 读一遍；`main.rs` 开始变长时回来看第 1 节。

技术栈前提：Rust 2021/2024 + eframe/egui 0.31 + Windows 10/11（Linux/macOS 可参考，但 DPI 与 Win32 部分不通用）。

---

## 1. 工程骨架：main.rs 只做拼装

**结论：`main.rs` 控制在 500 行以内，且只做三件事——建窗口、组装 App、调 `update()`。任何一块逻辑超过 150 行就该独立成文件。**

教训来源：功能一路往 `main.rs` 里加，最后 1863 行，其中 `impl App` 独占 880 行。改一个按钮要滚十分钟，且几乎无法写单测。

拆分后（可照搬的模块清单）：

| 模块 | 职责 | 典型行数 |
| --- | --- | --- |
| `main.rs` | 日志、DPI 初始化、eframe 启动、App 组装、`update()` 三行分派 | ~400 |
| `state.rs` / `app_state.rs` | `App` 结构体、房间列表、选中项、待确认动作等纯数据 | ~150 |
| `toolbar.rs` | 顶栏绘制 | ~120 |
| `room_list.rs` / `room_card.rs` | 房间区列表 + 单个房间卡片 | ~150 / ~300 |
| `settings_panel.rs` / `logs_panel.rs` | 设置页、日志页 | ~300 / ~100 |
| `room_ops.rs` | 对核心的批量/单条操作（开始、停止、自动录制开关、删除） | ~370 |
| `room_settings.rs` / `config_edit.rs` | 房间级设置、配置文件编辑 | ~150 / ~120 |
| `cli_args.rs` | 命令行参数解析与转发 | ~190 |
| `import.rs` / `import_flow.rs` | 旧配置导入、合并、预览 | ~190 / ~180 |
| `launcher.rs` | 录制核心生命周期（探活、启停、重试） | ~580 |
| `api.rs` | 核心 HTTP 接口封装 | ~340 |
| `dpi.rs` | DPI 感知、显示器枚举、窗口尺寸 | ~270 |
| `shortcuts.rs` | 全部快捷键一处定义 | ~270 |
| `player.rs` / `audio.rs` | 内嵌播放器、音频输出 | ~1450 / ~190 |
| `dump.rs` | 无界面自检子命令 | ~90 |

**拆分方法（别一次搬完）**：

1. 按「区块」搬，不按函数搬。先搬最独立的（CLI 参数、导入流程、工具栏绘制），每搬一个就 `cargo build`。
2. 跨模块可见性统一用 `pub(crate)`，不要图省事 `pub`。
3. 字段默认私有 → 搬出去后必然出现一堆「字段私有」编译错误，这是好事：说明耦合点在哪。
4. 搬完立刻清 `unused import`，否则警告会淹掉真问题。

---

## 2. Windows 高 DPI：最容易翻车的一节

### 2.1 必须先声明 DPI 感知

- 在 manifest 里声明 `dpiAwareness = PerMonitorV2`（有 `permonitorv2` 就够），并在启动时调 `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`，失败退 `PER_MONITOR_AWARE`，再退 `SYSTEM_AWARE`。
- 判断是否生效：调 `GetProcessDpiAwareness`，返回 `2` 才是每屏感知。别靠肉眼判断「看起来清楚」。

### 2.2 用系统 API 拿真实缩放，别猜

用 PowerShell P/Invoke 枚举显示器可以直接拿到权威值（`GetDpiForMonitor`、`GetMonitorInfo`）：

- 实测环境：主屏 2560×1600、raw 197 DPI；副屏 `-2560,0 ~ 0,1600`、raw 108 DPI。
- 用户把主屏设成 200% 后生效值是 **192**（egui 的 `ppp` 会显示 2.00）。

排查顺序建议：manifest → `GetProcessDpiAwareness` → 逐显示器 raw/effective DPI。三步走完再动代码。

### 2.3 `ViewportCommand::InnerSize` 不可靠（重要）

**实测：请求 1134 逻辑点的窗口，最终只有 1512 物理像素——被 eframe/winit 按系统密度又折了一次。** 高 DPI + 界面缩放叠加时，靠它算初始尺寸会得到「窗口小一圈、内容全挤在一起」。

可行的替代方案：**用 Win32 `SetWindowPos` 直接设物理像素**。

- 找出主窗口：`EnumWindows` 按「进程 pid 相同 + 可见 + 面积最大」筛。
- 设尺寸用 `SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE`，只改大小不动位置。
- 实测：192 DPI 下窗口做到 2267×1472，内容不再裁切。
- 时机：等 `ppp` 稳定（首帧渲染后）再算，别在 `CreationContext` 里就调。

### 2.4 顶栏在放大后一定会溢出

DPI 200% × 界面 150% 时，顶栏的「日志 / 150% / 设置 / 退出」会被左侧长文字压住。

两件套一起用：

- 文本：`.truncate()`（超长省略号），不要指望自动换行。
- 区域：`ui.scope(|ui| { ... })` 外套 `clip()`，确保文字绝不画到按钮上面。

先截文字再截区域只做一半会看到「文字被切了但还在压按钮」，两个都要。

---

## 3. 界面缩放（Ctrl +/-/0）

### 3.1 语义要先定死，否则越改越乱

**基准 = 系统缩放后的 `ppp`；`uiZoom = 100%` 表示完全跟随系统。** 界面上显示成三段式，用户才不会困惑：

```
系统缩放 200% × 界面 100% = 实际 200%
```

### 3.2 实现要点

- 快捷键：`Ctrl +` / `Ctrl -` / `Ctrl 0`（复位 100%），步进 10%，范围 clamp 到 70%~250%。
- `Ctrl + 滚轮` 同效：在 `raw_scroll_delta` 上判断 `modifiers.command`，注意滚轮方向与「事件被谁消费」。
- 缩放变化后**必须重算窗口尺寸**（走第 2.3 的 `SetWindowPos`），否则内容溢出。
- 持久化到设置文件（如 `uiZoom`），下次启动按「系统密度 × uiZoom」算初始尺寸。
- 快捷键判定要为后续单测留出纯函数：`clamp_zoom(from, dir)` 这类没有 UI 依赖的函数最容易测。

---

## 4. 快捷键设计：一次真实事故

**事故**：把「全部开启自动录制」绑到 `Ctrl+A`，与「全选」语义冲突。用户按了一次，16 个房间全部被改成自动录制，且看不出是谁改的（配置文件里只是 `AutoRecord.HasValue = true`）。

**归因过程（值得复用）**：

1. 先确认不是程序启动时写配置——GUI 启动路径不落盘，把 `config.json` 与历史备份逐字段比对，发现所有房间都是同一个值，像是被「批量设成开」。
2. 再看代码里谁能一次改所有房间：只有一个 `batch("auto_on")`。
3. 最后定位到绑定的键是 `Ctrl+A`。

**规则（直接照抄）**：

- 破坏性批量操作只用 **`Alt + 数字`**：`Alt+1` 全部开始、`Alt+2` 全部停止、`Alt+3` 自动全开、`Alt+4` 自动全关。
- 开和关**都要二次确认弹窗**，弹窗里写明「将影响 N 个房间」。
- `Ctrl + 字母` 只给无害操作（复制、刷新、聚焦搜索框）。
- 所有快捷键集中在一个 `shortcuts.rs`，禁止散落在各个面板里。

---

## 5. 与录制核心（CLI）集成

### 5.1 状态机

```
Pending → Starting → Ready
              ↓
        Failed / NotFound / Disabled  ← 可自动重试
```

### 5.2 三个必须修的结构性缺陷

1. **只探一次 = 永久红字**。如果 `bootstrap()` 只在 `Pending` 时调一次，一旦进入 `NotFound` 就再也不重探，用户放好了核心也不会恢复。→ 加 5 秒节流重探，只对 `NotFound / Failed / Disabled` 生效，`Pending / Starting / Ready` 走原流程。
2. **不收尸 = 重试被永久挡住**。`child.is_some()` 会一直为真。→ 重试前先 `try_wait()` 回收已退出的进程。
3. **Ready 后核心崩了界面还显示「已就绪」**。→ `tick()` 发现自己拉起的子进程退出时，置 `Failed("录制核心已退出，正在自动重启")`，交给重探去重启。

### 5.3 日志

状态文本每帧都在变（比如带秒数）就会刷屏。**改成「状态真的变了才写日志」**：`update()` 里 tick 前后取 `state_text()` 比较，不同才 `log`。

### 5.4 部署清单（「找不到录制核心」的常见原因）

- 核心目录相对 exe 定位（如 `exe目录/cli/`），发布包里必须真的带上，不能只带 exe。
- 常见翻车：做「测试副本」时只拷了 `exe + data`，没拷 `cli/`（60 MB），于是日志里全是「未找到录制核心 CLI」，而正式目录一切正常。**排查时先确认跑的是哪个目录。**
- 端口占用要能自动换口并在日志里写明实际端口。

---

## 6. 配置安全

- 录播姬 `config.json`（v3）里房间开关是 `{"HasValue": true, "Value": true}` 结构，不是裸 bool。写的时候保持原结构，别自己造。
- 写前备份带时间戳，写入用「临时文件 + rename」原子替换。
- 批量修改前二次确认；修改后热重载，不要要求用户重启。
- 排查「配置被改了」时：拿 `config.json` 和历史备份做逐字段 diff，比看代码更快定位是不是自己写的。

---

## 7. 测试策略（本次最大的收获）

### 7.1 分层

| 层 | 依赖 | 跑法 |
| --- | --- | --- |
| 纯逻辑单测（缩放 clamp、路径解析、配置序列化、绘图数值） | 无 | `cargo test`，秒级 |
| 媒体集成测试（播放器换档、切片续播、PK 分辨率切换、音频） | 需要 ffmpeg，可能需要真实录像 | `#[ignore]`，单独跑 |

### 7.2 五条硬规则

1. **绝不静默 `return`**。缺素材就 `return` 时 cargo 记 ok，等于假绿（本次曾因此误判「6 个通过」）。缺依赖就 `panic` 并写清「请设置 RS_TEST_FFMPEG 指向 ffmpeg.exe」。
2. **`#[ignore]` 必须带原因**：`#[ignore = "需要 ffmpeg 生成素材，用 --ignored 跑"]`。
3. **断言从素材探测值推导**，不写死分辨率/帧率/时长。用 `ffprobe` 读出宽高、帧率、时长，再断言「画布 == 探测宽高」「帧数 ≥ 时长×帧率×40%」。写死 `1080/1920/240` 的结果是换个素材就红。
4. **时间阈值给余量并打印实测**。切换空档阈值从 900ms 放宽到 1200ms，同时 `println!` 出实测值——以后调阈值有依据，不是拍脑袋。
5. **相对断言优先于绝对断言**。`off > dur*0.5` 表达的是「不要从第 0 秒开始」，比 `off > 60.0`（隐含要求素材 > 62 秒）稳健得多。同理，「PK 段比竖屏宽」是素材属性而不是播放器行为，改成「各自不小于自身宽度 40%」。

### 7.3 素材自给

没有真实录像也能跑：

```powershell
$env:RS_TEST_FFMPEG = 'F:\ffmpeg-9.1-full_build\bin\ffmpeg.exe'
# 可选：有真实录播就用真实的，没有就 ffmpeg 现造
# $env:RS_TEST_CLIP_A = 'D:\录播姬\xxx.flv'
cargo test --release -- --ignored --test-threads=1
```

实现要点：

- `clip_or_make()`：环境变量有值用真实文件，否则 `ffmpeg -f lavfi -i testsrc2=size=WxH:rate=30 -f lavfi -i sine=frequency=440` 现造，加音轨（音频测试要解出非静音）。
- 缓存到 `%TEMP%\rs_test_fixtures`，文件名带规格，规格对得上就复用（56 MB 的素材重造一次几十秒，不值得）。
- 模拟「边录边写」时，喂数据速率按素材实际码率算（`文件大小 / 时长`），不要写死 500 KB/s。

实测参考：23 passed / 9 ignored（0.01s）；`--ignored` 全绿约 116s；不设 `RS_TEST_FFMPEG` 时明确 FAILED。

---

## 8. 构建与部署

```powershell
$env:CARGO_TARGET_DIR = 'E:\rs_build_target'   # 固定产物目录，别让 cargo 到处建 target
cargo build --release
cargo test --release
```

- 部署前把旧 exe 备份成 `xxx.exe.old-yyyyMMdd-HHmmss`，回滚只需要改名。
- 部署后验证用**后台实例 + 日志 + `PrintWindow` 截图**，不要在用户正在用的实例上点按钮，也不要模拟键鼠（会把用户鼠标抢走）。
- 打包脚本（`tools/package.ps1`）里要包含 `cli/` 目录，并检查 ffmpeg/ffprobe 是否在 PATH 或同目录。

---

## 9. 排错工具箱

- 日志优先：GUI 的日志文件比控制台可靠，尤其在无窗口启动时。
- 无界面自检子命令（`dump.rs`）：`--dump-settings` / `--dump-room` / `--probe-room` / `--find-recording` / `--add-room`，能在不弹窗的情况下验证核心逻辑。
- 截图验证：`PrintWindow` 抓的是窗口内容，不受遮挡影响，也不需要激活窗口。
- git/网络：远端走加速代理（如 `ghfast.top`）时通常只支持 fetch；push 要么直连 GitHub，要么走 REST API（blobs → tree → commit → update ref）。推 tag **必须用 git push**，用 API 建 tag 不会触发 `push` 事件，CI 不会跑。

---

## 10. CI 约定（本仓库）

- `.github/workflows/rs-gui-release.yml`：监听 `rust-gui` / `rust-gui-settings` 分支 push 和 `rs-v*` tag，windows-latest 构建。
- `.github/workflows/build.yml`：所有分支 + PR，主要跑上游 WPF 的 .NET 测试。
- 想让 Rust GUI 的改动不被上游构建干扰，就把 workflow 的 `branches` 限定到 Rust 分支。

---

## 11. 新项目起步 checklist

- [ ] `main.rs` 只做拼装；功能超过 150 行就独立成文件
- [ ] manifest 声明 PerMonitorV2 + 运行时 `SetProcessDpiAwarenessContext` 三级回退
- [ ] 窗口尺寸用 Win32 `SetWindowPos`，不用 `ViewportCommand::InnerSize`
- [ ] 顶栏 `truncate` + `clip` 双保险
- [ ] 缩放语义写死为「系统 × 界面」，并持久化 `uiZoom`
- [ ] 批量/破坏性操作只用 `Alt+数字` + 二次确认
- [ ] 核心探活带 5 秒重探、`try_wait` 收尸、Ready 后崩溃自愈
- [ ] 状态日志只在变化时写
- [ ] 发布包必须带 `cli/`；启动日志打印实际工作目录与端口
- [ ] 测试：纯逻辑单测秒级；媒体测试 `#[ignore = 原因]`；缺依赖 panic 不 return
- [ ] 断言从 `ffprobe` 探测值推导，阈值打印实测
- [ ] `CARGO_TARGET_DIR` 固定；部署前备份旧 exe
- [ ] 验证不碰用户实例、不模拟键鼠
