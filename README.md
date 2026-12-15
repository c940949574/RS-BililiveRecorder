<div align="center">
  <img src="docs/icon.png" width="110" alt="RS 录播姬">

# RS 录播姬

哔哩哔哩直播录制工具的 Rust 桌面版 · 桌面层与录制核心均为 Rust 实现

[下载](#下载) · [功能](#功能) · [从源码构建](#从源码构建) · [配置示例](#配置示例) · [关于上游](#关于上游与许可)

</div>

![主界面](docs/screenshot-main.png)

## 这是什么

RS 录播姬是 [BililiveRecorder](https://github.com/BililiveRecorder/BililiveRecorder) 的衍生发行版，和上游的关系很明确：

- **录制核心自研**：核心换成 [`rs-rec-core`](rs-rec-core/README.md)（Rust，单文件约 3.3 MB），对外 HTTP API 与官方 `BililiveRecorder.Cli` 完全一致，GUI 不需要改；配置、分段、文件名模板、弹幕 XML、Webhook 格式都跟官方对齐；
- **界面重写**：桌面层用 Rust + egui 实现，单 exe 启动，两层都不依赖 .NET 运行时；
- **配置互通**：能直接导入旧版 WPF 的 `config.json` 和 `gui-settings.json`，也可只导入房间、保留现有设置，导入前自动备份。

> 核心的内存占用从约 128 MB 降到 13~18 MB；弹幕、Webhook 已在 Rust 侧实现并实测通过。唯一的能力差异是官方 `UserScript` 的 JS 不执行（内核没有 JS 运行时），改用外部命令钩子 `PostProcessCommand`，细节见 [`rs-rec-core/README.md`](rs-rec-core/README.md)。

## 成熟度（v1.0.1）

日常使用这条主线上，该有的都跑通了，可以直接拿来当主力：

- **录制**：FLV 与 HLS/fMP4 两条路径、H.264 / HEVC / AV1 选流、按时长与标题分段、断流重连与看门狗、弹幕 XML（含 raw / 礼物 / SC / 上舰）、封面、Webhook、文件名模板，均已在真实直播间连续录制验证；
- **界面**：房间增删改查、批量操作、搜索排序筛选、日志面板、录制设置（常用 + 高级）、播放器设置页、旧配置导入，功能完整；
- **播放器**：Media Foundation 硬解 H.264 / HEVC / AV1 + `WGL_NV_DX_interop2` 零拷贝上屏，1080p60 实测 120~230 帧/秒；拖动进度条、追到最新、暂停留帧、混合输出（AMD 核显 + NVIDIA 独显）都修好了；
- **分发**：GUI 与核心都是 Rust 单文件，两个 exe 合计约 15 MB，不依赖 .NET，解压即用。

仍然粗糙的地方集中在边缘场景：没有自动更新、只出 Windows x64、不含官方 WPF 的「工具箱」（坏文件修复 / 转封装），详见文末「已知限制」。

## 功能

- 多房间同时录制，主播开播自动开始（自动录制按房间单独记忆）
- 添加前先校验房间号：向 B 站确认房间存在，不存在的直接拦下；短号自动换算成真实房间号，并显示主播名与开播状态；重复房间自动跳过
- 房间卡片实时状态：开播 / 录制中 / 空闲、直播间标题、码率曲线（近 3 分钟，含 MA3 / MA10）、当前写入速度与文件体积（写入速度按两次轮询的字节增量算，不取核心的毫秒级瞬时值）
- 批量操作：刷新全部、全部开始、全部停止、自动录制全开 / 全关
- 查找房间：按标题、主播名、房间号搜索，可切排序方式与状态筛选
- 录制策略：标准 / 原始数据两种录制模式，按时长自动分段（默认 39 分钟）、按标题变化分段、弹幕记录
- 画质优先级：`recordingQuality` 按 `avc10000,hevc10000` 这种「编码+档位」顺序挑流；配置的档位全都不存在时回退到「FLV 优先、qn 最高」，不会为了死等某一档而错过整场
- 标题过滤与分段：`titleFilterPatterns` 命中就不录（黑名单，按行拆分多条正则），`cuttingByTitle` 在标题变化时切新文件——FLV 与 HLS 两条路径都支持，切点只落在视频关键帧上，保证新文件第一帧能解
- 看门狗：`timingWatchdogTimeout` 是「读空闲」语义，流挂住不再吐字节就到点断开重连，不会一卡几十分钟
- 封面：`saveStreamCover` 开录时把直播间封面存成与录像同名的 `.cover.jpg`，下载失败重试 3 次
- 弹幕原始数据：`recordDanmakuRaw` 会给 XML 每个元素加 `raw` 属性，塞进原始 JSON（弹幕取 `info` 数组，SC / 礼物 / 上舰取 `data` 对象）
- 礼物消息：新旧两种编码都认——`SEND_GIFT`（JSON）和 `SEND_GIFT_V2`（`data.pb` 是 base64 的 protobuf，按官方 `SendGiftBroadcast` 字段号解，一条消息带多件礼物时逐件写 `<gift>`）
- 文件名模板：Fluid 模板，支持房间子目录，可「用示例数据测试」即时预览结果
- 高级设置：网络、时序、用户脚本、Webhook，每一项都能跟随全局或按房间单独覆盖
- 导入旧配置：整体导入，或「仅导入房间」——只把房间按房间号合并进现有配置，保留当前的全局录制设置
- 日志面板：按级别过滤、一键复制当前列表
- 内嵌播放器：房间卡片「⏵ 播放」直接在程序里看，不再弹外部播放器窗口
  - 硬解：H.264 / HEVC / AV1 走 Media Foundation，`WGL_NV_DX_interop2` 零拷贝上屏，1080p60 实测 120~230 帧/秒；显卡跟不上时自动退回软解
  - 双卡：混合输出（核显 + 独显）下按当前 GL 上下文选卡，跨卡注册直接失败也不会崩
  - 跟播：打开正在录制的文件时直接跳到实时位置；播放中可拖进度条回看，「⏭ 回到最新」一键追上直播
  - 暂停保留最后一帧，恢复播放不重建窗口；切成多个 FLV 时自动接上
  - 画质档：原始分辨率 / 清晰 720p / 流畅 360p；竖屏源按源比例输出，不再被压进 16:9 画布
  - 声音走独立 ffmpeg 通路 + cpal 输出，音量可调
  - 窗口随拖随变：画面按源比例缩放，底部控制栏自动折行，不会和画面重叠
- 关窗口可最小化继续录制；`--dump-settings` 打印实际生效的全部设置、`--probe-room <房间号>` 校验房间号，方便排查

> 原始数据模式（RawData）不支持分段，需要分段请使用标准模式。

## 下载

到 [Releases](https://github.com/c940949574/RS-BililiveRecorder/releases) 下载 `RS录播姬-<版本>-win64.zip`，解压后双击 `RS录播姬_<版本>.exe` 即可，无需安装，也不需要 .NET。

| 路径 | 说明 |
| --- | --- |
| `RS录播姬_<版本>.exe` | 界面 |
| `rs-rec-core_<版本>.exe` | 录制核心，由界面自动拉起和管理（界面按 `rs-rec-core_*.exe` 里版本号最高的那个索引） |
| `data\config.json` | 录制设置（全局 + 每个房间），核心读写 |
| `data\gui-settings.json` | 界面设置（主题、保存目录、轮询间隔等） |
| `录播文件\` | 默认录像目录，可在设置里改 |

内嵌播放器需要 `ffmpeg.exe` 和 `ffprobe.exe`：把它们放在 `RS录播姬.exe` 同目录，或在「设置 → 播放」里指向 ffmpeg 所在目录（也可以是 ffplay.exe 的路径，程序会自己去同级找）。没有 ffmpeg 时录制、其它功能都正常，只是播放不可用。

## 快速上手

1. 在「添加房间」输入房间号或直播间链接（如 `live.bilibili.com/12345`），回车或点「添加」——会先校验房间是否存在，不存在会直接提示，短号会自动换成真实房间号；
2. 卡片右上「…」可以打开直播间、复制房间号 / 标题，或只给这个房间单独设置；
3. 工具栏点「自动录制全开」，之后主播开播会自动开始录制；
4. 「设置 → 连接与界面」改保存目录，「设置 → 常用录制」改分段、弹幕和文件名模板；
5. 想沿用旧版录播姬的房间，「设置 → 引入设置 → 仅导入房间」只合并房间，不动现有全局设置。

## 从源码构建

只需要 Rust（1.85+，edition 2024），界面和核心都不用 .NET：

```powershell
# 只编译界面
cargo build --release --manifest-path BililiveRecorder_RustGui\Cargo.toml

# 出完整发行包（GUI + rs-rec-core + 使用说明，产出 zip）
pwsh BililiveRecorder_RustGui\tools\package.ps1 -OutDir .\out
```

打包脚本会读两个 `Cargo.toml` 的版本号，产出 `RS录播姬_<版本>.exe` 与 `rs-rec-core_<版本>.exe`。

图标由 `BililiveRecorder_RustGui\assets\app.ico`（7 档尺寸，编译进 exe）提供，窗口 / 任务栏图标读取同目录的 `app_256.png`。

## 配置示例

默认文件名模板：

```
{{ name | unescape }}-{{ roomId }}/{{ name | unescape }}_{{ "now" | time_zone: "Asia/Shanghai" | format_date: "yyMMdd-HHmmss" }}_{{ title | unescape }}.flv
```

渲染结果：

```
鱼吃鲨鲨-1743783069/鱼吃鲨鲨_261202-211155_这么大事早点说啊.flv
```

## 已知限制

- 目前只提供 Windows x64 构建（GUI 的进程管理、硬解与窗口逻辑都是 Windows 实现）；
- 内嵌播放器默认走纯 Rust 解码（自带 FLV/fMP4 解封装 + Media Foundation 硬解），**不需要 ffmpeg 也能播**；`ffmpeg.exe` / `ffprobe.exe` 只是兜底：非 AAC 音轨（AC-3 / E-AC-3 等）、以及纯 Rust 解码报错时的备用链路。硬解扩展不可用时退回软解，此时 1080p60 会比较吃力，建议降到 720p 档；
- 不含官方 WPF 版的「工具箱」（旧录像修复 / 转封装），需要修复损坏文件请用官方版；
- 暂无自动更新，升级方式是替换整个目录（`data\` 可以保留）。

## 关于上游与许可

本项目是 [BililiveRecorder](https://github.com/BililiveRecorder/BililiveRecorder) 的衍生作品，按 **GPL-3.0** 发布，与上游一致。
录制核心 `BililiveRecorder.Cli` 的版权归 genteure 及上游贡献者所有，本项目只重写了桌面界面并调整了发行方式。
上游文档：<https://rec.danmuji.org/>