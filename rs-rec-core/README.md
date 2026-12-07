# rs-rec-core

RS 录播姬的录制核心，Rust 实现，二进制单文件（约 2.2 MB），对外提供与官方 `BililiveRecorder.Cli` 相同的 HTTP API，GUI 不用改任何东西就能接。

```
rs-rec-core.exe run --bind 7670 --config-override config.json D:\录播姬
```

## 为什么重写

- **内存**：官方 C# 核心长驻约 128 MB，这里是 13~18 MB（4 房间待机 13.8 MB，3 路并发录制 18.3 MB）
- **启动**：无 .NET 运行时依赖，冷启动几十毫秒
- **可控**：分段、时间戳修复、弹幕、webhook 都在自己手里，出问题能直接定位到行

## 能力

| 能力 | 状态 | 说明 |
|---|---|---|
| FLV 录制 | ✅ | 标准模式下重写 tag header（时间戳段内归零） |
| 原始数据模式 | ✅ | `RecordMode=1`，tag 逐字节落盘，时间戳保留直播原值（见下） |
| HLS(fMP4) 录制 | ✅ | 分片并行预取 + 按序直拼 + `tfdt` 平移，不转码；master playlist 自动剥一层 |
| 同连接分段 | ✅ | 一条连接内换文件，段间零丢失 |
| 时间戳跳变修复 | ✅ | 应对赛事/拼接流的时间戳回跳（原始模式不做） |
| 文件名模板 | ✅ | Fluid 子集，官方默认模板可原样渲染；留空用「主播名_时间_标题」 |
| 弹幕录制 | ✅ | 与视频同名 `.xml`，格式对齐官方 `BasicDanmakuWriter`；开关改完即时生效；`RecordDanmakuRaw` 加 `raw` 属性 |
| 画质优先级 | ✅ | `RecordingQuality`（`codec+qn` 逗号串，顺序即优先级），全不命中回退到 FLV 优先、qn 最高 |
| 标题过滤 / 按标题切段 | ✅ | `TitleFilterPatterns` 黑名单（按行多条正则），`CuttingByTitle` 在关键帧处切新文件；FLV 与 HLS 都生效 |
| 礼物消息 | ✅ | `SEND_GIFT`（JSON）与 `SEND_GIFT_V2`（`data.pb` base64 protobuf）都解析，一条多礼物逐件落 `<gift>` |
| 看门狗 | ✅ | `TimingWatchdogTimeout` 是读空闲语义，流不吐字节就到点断开重连 |
| 封面保存 | ✅ | `SaveStreamCover` 存成同名 `.cover.jpg`，失败重试 3 次 |
| Webhook V1 / V2 | ✅ | 文件级 + 六种生命周期事件 |
| 录制后处理 | ⚠️ | 外部命令钩子，**不跑 JS**（见下） |
| 配置 API | ✅ | `/api/config/*`、`/api/room/*` 全实现，改动即时生效并落盘 |
| HLS(TS) | ❌ | 只做 fMP4，选流时也会跳过 ts |

## 子命令

| 命令 | 用途 |
|---|---|
| `run --bind <port> --config-override <cfg.json> <workdir>` | 服务模式，GUI 用的就是这个 |
| `probe <url>` | 问一个正在跑的核心：版本、房间、日志 |
| `bili <roomId>[,<roomId>…]` | 只查房间信息与开播状态，不录制 |
| `pull <roomId> [秒] [输出]` | 拉一段真实流存盘，冒烟用 |
| `hls "<m3u8>" [秒] [输出]` | 直接把一个 m3u8 丢给 HLS 引擎，单独压测轮询 |
| `danmaku <roomId> [秒] [输出xml]` | 只连弹幕，验证协议；读环境变量 `RS_DANMAKU_COOKIE` 带登录态 |

## 配置

沿用官方 `config.json` 的 `global` 段，键名与语义完全一致（PascalCase + `{HasValue, Value}`）。

**分段**：`CuttingMode`（0 关 / 1 按时长 / 2 按标题）、`CuttingNumber`（分钟）。

**录制模式**：`RecordMode`（0 标准 / 1 原始数据）。标准模式会重写 tag header、把时间戳归到段内 0 起点、顺带修跳变；
原始模式把读到的 tag（11 字节头 + body + `PreviousTagSize`）原样写盘，时间戳保留直播原值，一个字节都不改。
代价是流本身时间戳崩了也照写，播放器可能花屏——这正是"原始"的含义。HLS 路径目前不支持原始模式。

**文件名模板**：`FileNameRecordTemplate`，Fluid 子集。官方默认那行可以直接用：

```
{{ roomId }}-{{ name | unescape }}/录制-{{ roomId }}-{{ "now" | time_zone: "Asia/Shanghai" | format_date: "yyyyMMdd-HHmmss-fff" }}-{{ title | unescape }}.flv
```

支持 `roomId` `shortId` `name` `title` `areaParent` `areaChild` `year` `month` `day` `hour` `minute` `second` `timestamp`，
过滤器 `unescape` `truncate: N` `default: "x"` `format_date: "yyyyMMdd-HHmmss-fff"` `time_zone`（只有 +8）。
`/` 分目录、`..` 会被拒绝、非法字符换 `_`。**留空则沿用「主播名-房间号/主播名_时间_标题」**，升级不会改变你现有目录结构。

**弹幕**：`RecordDanmaku`（默认 false）、`RecordDanmakuSuperChat`、`RecordDanmakuGift`、`RecordDanmakuGuard`、`RecordDanmakuFlushInterval`。
这几个键改完立刻生效，不用重启核心。
没有 cookie 时昵称会被 B 站打码成 `L***`、uid=0，要完整信息得在 GUI 填 `SESSDATA` + `buvid3`。

**Webhook**：`WebHookUrls`（V1，每个文件一次）、`WebHookUrlsV2`（六种事件），换行分隔多地址。
发送走独立线程队列，单地址最多 3 次退避重试，域名黑名单与官方一致（bilibili、hdslb 等拒发）。

**录制后处理**：`PostProcessCommand`（本项目新增，官方没有）。**官方 `UserScript` 里的 JS 不会执行** —— 这里没有 JS 运行时。

```json
"PostProcessCommand": { "HasValue": true, "Value": "ffmpeg -y -i {file} -c copy {dir}\\{filename}.remux.mp4" }
```

占位符：`{file}` `{filename}` `{dir}` `{roomId}` `{name}` `{title}` `{duration}` `{size}` `{event}`（`segment` / `session`）。
每段录完和整轮结束各触发一次，`cmd /C` 隐藏窗口执行，实测单次开销 0.03 秒。

## 几个实现上的坑（踩过才知道）

**弹幕 WebSocket 帧掩码只能 4 字节**。把 16 字节 key 全塞进帧头，服务端连上一个字节不回就 EOF。诊断靠打印帧头 hex 对长度。

**`action=8` 是认证成功回执**，不是"要求重连"。当成错误处理会在收到 26 字节后直接退出。

**新接口 `getDanmuInfo` 匿名必被风控**（`code=-352`，试过完整 wbi 签名和服务器下发的真 buvid3 也不行），换老接口 `room/v1/Danmu/getConf` 才通。

**`protover` 决定压缩算法**。声明 2 服务端只发 zlib，绕开没有 brotli 依赖的死路。

**`getConf` 的 token 只认老集群**。这个接口现在返回的列表第一位已经是 `zj-cn-live-comet.chat.bilibili.com`（新版 comet），但配发的 token 在新节点上握手成功、认证回执也不报错，之后**一个字节都不推**——看着像连上了，其实什么都没收到。所以取服务器时优先挑列表里的 `broadcastlv.chat.bilibili.com`（老集群），没有再退回第一个。

**HLS 轮询必须有最小间隔**。早期版本"没新片就按目标时长一半等"，分片目标时长小的流会掉到 100ms 一轮；下载完一片立刻重拉 m3u8 那条路径更是没有任何间隔。现在每轮强制 ≥300ms（上限 1.5s），空转越久等越久，单轮最多追 8 片，失败额外退避。

实测（单路 HLS，60 秒）：**轮询 119 次、CPU 0.312 秒、72 片、失败 0、漏片 0**。

**B 站 fMP4 的对外地址常常是 master playlist**，里面没有 `EXT-X-MAP`，不先剥一层会被误判成"取不到 init 段"直接失败。

**`SEND_GIFT_V2` 只能解 protobuf**。JSON 外壳里除了 `dmscore` 什么都没有，礼物内容全在 `data.pb`（base64 的 `bilibili.live.gift.v1.SendGiftBroadcast`）。字段号以官方 `BililiveRecorder.Core/Api/Danmaku/SendGiftV2Broadcast.cs` 为准，不要凭样本猜。实测一条（德云色 545068，2026-12-07）：广播 `#1` uid、`#2` 用户名、`#10` 礼物项、`#11` switch；礼物项 `#1` id、`#2` 名称、`#3` 数量、`#5` 单价、`#7` 总价、`#8` 币种（`gold`）。一条消息可能带多件礼物，所以要能拆出多条 `<gift>`。

**HLS 分片必须并行下载、串行写盘**。一片下完再下下一片，4K 流单轮 8 片就是 8 个 RTT 串起来，很容易追不上直播进度。
现在每轮先并发拉齐（`std::thread::scope` + 共享连接池），再按 `seq` 顺序写文件 —— 下载可乱序，写盘不能乱，否则 moof/mdat 顺序错，播放器直接不认。

实测（6 号厅 4K，40 秒）：**53 片 / 失败 0 / 漏片 0 / 拉 m3u8 7.7s / 下分片 9.0s / 12.6 MB**，轮询 72 次即追平，没有积压。

**`/api/misc/generateFileName` 的响应形状是官方的三点**（`status` / `relativePath` / `errorMessage`）。
早期回成 `{ok, message}`，GUI 的"用示例数据测试"按钮因此永远判失败 —— 看着像模板坏了，其实是接口契约不对。

## 构建

```powershell
cargo build --release --locked
cargo test --locked
```

产物 `target/release/rs-rec-core.exe`。CI 见 `.github/workflows/rs-core.yml`（Windows 上构建 + 测试 + clippy + 冒烟 + 上传 artifact）。

## 部署与回滚

- 部署：把 exe 覆盖到 `cli\BililiveRecorder.Cli.exe`，重启核心。GUI 冷启动会自动拉起。
- 回滚：改回官方 exe，配置格式两边通用，不需要迁移。
- 详细步骤、行为差异、故障排查见 [`docs/部署与回滚.md`](docs/部署与回滚.md)；分段实现细节见 [`docs/录制核心-同连接分段.md`](docs/录制核心-同连接分段.md)。
