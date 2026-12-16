# 组装 RS 录播姬的 Windows 发布包：GUI + Rust 录制核心（rs-rec-core）
# 用法：pwsh tools\package.ps1 [-OutDir <目录>] [-SkipCore] [-FFmpegDir <目录>]
#
# 命名约定（v1.0.1 起）：两个 exe 的文件名都带版本号
#   RS录播姬_<GUI 版本>.exe        界面
#   rs-rec-core_<核心版本>.exe     录制核心（界面按 rs-rec-core_*.exe 里版本最高的那个索引）
param(
    [string]$OutDir = "E:\AI-models\RS录播姬",
    # 跳过核心编译：只在已经编译过、只想重出包时用
    [switch]$SkipCore,
    # 独立 ffmpeg/ffprobe 所在目录。留空则依次找：环境变量 RS_FFMPEG_DIR → 程序目录\ffmpeg\bin → 本机常见路径
    [string]$FFmpegDir = ''
)

$ErrorActionPreference = 'Stop'

$guiRoot  = Split-Path -Parent $PSScriptRoot          # ...\BililiveRecorder_RustGui
$repoRoot = Split-Path -Parent $guiRoot               # ...\BililiveRecorder
$dist     = Join-Path $guiRoot 'dist\RS录播姬'
$coreProj = Join-Path $repoRoot 'rs-rec-core'

$guiVer  = (Select-String -Path (Join-Path $guiRoot 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
$coreVer = (Select-String -Path (Join-Path $coreProj 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
Write-Host "GUI 版本 $guiVer，核心版本 $coreVer"

if (Test-Path $dist) { Remove-Item -LiteralPath $dist -Recurse -Force }
New-Item -ItemType Directory -Force -Path $dist | Out-Null

if (-not $SkipCore) {
    Write-Host '== 编译录制核心 rs-rec-core（Rust，单文件，不需要 .NET）=='
    & cargo build --release --manifest-path (Join-Path $coreProj 'Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw '录制核心编译失败' }
}

$coreSrc = Join-Path $coreProj 'target\release\rs-rec-core.exe'
if (-not (Test-Path $coreSrc)) { throw "找不到核心产物：$coreSrc" }
Copy-Item $coreSrc (Join-Path $dist "rs-rec-core_$coreVer.exe") -Force

Write-Host '== 编译 GUI =='
& cargo build --release --manifest-path (Join-Path $guiRoot 'Cargo.toml')
if ($LASTEXITCODE -ne 0) { throw 'GUI 编译失败' }
Copy-Item (Join-Path $guiRoot 'target\release\bililiverecorder-rustgui.exe') (Join-Path $dist "RS录播姬_$guiVer.exe") -Force

# 独立的 ffmpeg.exe / ffprobe.exe：内嵌播放器和时长探测要用，
# 不让用户再去满世界找 ffmpeg，也不把解码库静态焊进 GUI。
$cand = @()
if ($FFmpegDir) { $cand += $FFmpegDir }
if ($env:RS_FFMPEG_DIR) { $cand += $env:RS_FFMPEG_DIR }
$cand += (Join-Path $guiRoot 'ffmpeg\bin')
$cand += 'F:\ffmpeg-9.1-full_build\bin'
$ffSrc = $null
foreach ($c in $cand) {
    if ($c -and (Test-Path (Join-Path $c 'ffmpeg.exe'))) { $ffSrc = $c; break }
}
if ($ffSrc) {
    Write-Host "== 带上独立 ffmpeg（$ffSrc）=="
    Copy-Item (Join-Path $ffSrc 'ffmpeg.exe') $dist -Force
    Copy-Item (Join-Path $ffSrc 'ffprobe.exe') $dist -Force
} else {
    Write-Warning '没找到 ffmpeg.exe，发布包里不含播放/探测用的 ffmpeg（用户需自己放）'
}

# 清掉试跑留下的运行时文件，发布包里不要带日志和个人设置
foreach ($junk in @('cli', 'data', '录播文件')) {
    $p = Join-Path $dist $junk
    if (Test-Path $p) { Remove-Item -LiteralPath $p -Recurse -Force }
}

$readme = @"
RS 录播姬 $guiVer
=================

解压后双击 RS录播姬_$guiVer.exe 即可，不需要安装 .NET 或任何运行库。
界面会自动拉起同目录的录制核心 rs-rec-core_$coreVer.exe 并管理它的生命周期。

目录说明
  RS录播姬_$guiVer.exe          界面
  rs-rec-core_$coreVer.exe      录制核心（别改名、别挪走；界面认 rs-rec-core_*.exe 里版本最高的那个）
  data\config.json              录制设置（全局 + 每个房间），核心读写
  data\gui-settings.json        界面自己的设置
  data\cli.log                  录制核心日志
  录播文件\                     默认录像保存目录（可在「设置」里改）

常用操作
  添加房间：输入房间号、直播间链接（live.bilibili.com/12345 等）后回车/点「添加」；
      主播主页链接 space.bilibili.com/xxx 不支持
  管理房间：卡片右上「…」里可打开直播间、复制房间号/标题、单独设置房间，
      房间设置里每个选项可「跟随全局」或单独覆盖（注意：文件名模板只能是全局的）
  批量操作：工具栏「刷新全部 / 全部开始 / 全部停止 / 自动录制全开 / 自动录制全关」
  查找房间：工具栏搜索框支持标题、主播名、房间号；右侧可切排序与状态筛选
  日志：底部表格按级别着色，可只看某个级别，点「复制」把当前列表复制到剪贴板
  播放已录/正在录的文件：房间卡片右侧「⏵ 播放」在程序内直接播放（可选原始/720p/360p，
      可拖进度条回看、「回到最新」追上直播）；播放器自己找同目录的 ffmpeg.exe 与
      ffprobe.exe（发布包已自带这两个独立 exe），也可在「设置 → 播放器」里另指目录
  修改保存目录：设置 → 连接与界面 → 录制文件保存目录（保存后核心会自动重启）
  修改录制行为：设置 → 常用录制（录制模式、分段、弹幕、文件名模板、Webhook），
      设置 → 高级录制（网络、时序、用户脚本）。每个选项勾上才覆盖默认值。
  房间目录名与文件名：由「文件名模板」决定，默认是
      主播名-房间号/主播名_时间_标题.flv；改完可点「用示例数据测试」预览结果
  排查设置问题：命令行运行 RS录播姬_$guiVer.exe --dump-settings（会打印读到/回写的全部设置）
  换机器/升级迁移：设置 → 连接与界面 → 「从旧设置文件导入」，
      选旧版 data\config.json（房间 + 录制设置）或 gui-settings.json（界面设置），
      确认后自动备份现有配置并重启录制核心；也可以命令行
      RS录播姬_$guiVer.exe --import-config <旧 config.json>
  后台录制：设置 → 连接与界面 → 勾选「点关闭按钮时最小化，录制继续」；
      工具栏另有「仅退出界面」——只关窗口，录制核心留在后台继续录，
      下次打开界面会自动接管。要真正收尾退出请用「退出」。
  出问题找原因：工具栏点「诊断」，会把版本、核心状态、显卡/解码器、有没有 ffmpeg、
      各房间的录像文件、两条日志末尾写进 data\diag-时间.txt 并自动打开，
      把这个文件发给开发者就能定位问题。

更多：https://rec.danmuji.org/
"@
Set-Content -Path (Join-Path $dist '使用说明.txt') -Value $readme -Encoding utf8

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$zip = Join-Path $OutDir "RS录播姬-$guiVer-win64.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path (Join-Path $dist '*') -DestinationPath $zip -CompressionLevel Optimal

Write-Host ''
Write-Host ('GUI  ：' + (Join-Path $dist "RS录播姬_$guiVer.exe"))
Write-Host ('核心 ：' + (Join-Path $dist "rs-rec-core_$coreVer.exe"))
Write-Host ('压缩包：' + $zip)