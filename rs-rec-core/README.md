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
| FLV 录制 | ✅ | 原样落盘，不转码 |
| HLS(fMP4) 录制 | ✅ | 分片直拼 + `tfdt` 平移，不转码；master playlist 自动剥一层 |
| 同连接分段 | ✅ | 一条连接内换文件，段间零丢失 |
| 时间戳跳变修复 | ✅ | 应对赛事/拼接流的时间戳回跳 |
| 弹幕录制 | ✅ | 与视频同名 `.xml`，格式对齐官方 `BasicDanmakuWriter` |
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
| `danmaku <roomId> [秒] [输出xml]` | 只连弹幕，验证协议 |

## 配置

沿用官方 `config.json` 的 `global` 段，键名与语义完全一致（PascalCase + `{HasValue, Value}`）。

**分段**：`CuttingMode`（0 关 / 1 按时长 / 2 按标题）、`CuttingNumber`（分钟）。

**弹幕**：`RecordDanmaku`（默认 false）、`RecordDanmakuSuperChat`、`RecordDanmakuGift`、`RecordDanmakuGuard`、`RecordDanmakuFlushInterval`。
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

**HLS 轮询必须有最小间隔**。早期版本"没新片就按目标时长一半等"，分片目标时长小的流会掉到 100ms 一轮；下载完一片立刻重拉 m3u8 那条路径更是没有任何间隔。现在每轮强制 ≥300ms（上限 1.5s），空转越久等越久，单轮最多追 8 片，失败额外退避。

实测（单路 HLS，60 秒）：**轮询 119 次、CPU 0.312 秒、72 片、失败 0、漏片 0**。

**B 站 fMP4 的对外地址常常是 master playlist**，里面没有 `EXT-X-MAP`，不先剥一层会被误判成"取不到 init 段"直接失败。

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
