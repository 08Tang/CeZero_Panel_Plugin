# 打包辞零面版插件开发包（cezero-panel-devkit）
#
# 产物结构：
#   cezero-panel-devkit/
#   ├── release/                  面板本体（干净版，双击即用）
#   ├── plugin-sdk/               插件 SDK（ABI + 示例 + Nginx 插件源码）
#   ├── demo-package/             示例插件安装包（.zip，可直接装进面板）
#   └── README.md                 开发包说明
#
# 用法（在 devkit 仓库根目录）：
#   pwsh -File tools/package-devkit.ps1
#
# 可选参数：
#   -OutDir   输出目录，默认 <仓库>/dist
#   -SkipBuild 跳过编译，直接用现有产物
#
# 注意：这个脚本**不碰**开发用的 cezero-panel/ 目录，
# 而是新建一个干净的 release/，避免把运行数据（日志、配置）打进去。

[CmdletBinding()]
param(
    [string]$OutDir,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $Root 'dist' }

$Name    = 'cezero-panel-devkit'
$Version = '3.11.2'
$Stamp   = Get-Date -Format 'yyyyMMdd'

Write-Host "=== 打包 $Name $Version ===" -ForegroundColor Cyan
Write-Host "仓库: $Root"
Write-Host "输出: $OutDir"

# ---------------------------------------------------------------- 编译

if (-not $SkipBuild) {
    Write-Host "`n[1/5] 编译插件 SDK..." -ForegroundColor Yellow
    Push-Location $Root
    try {
        cargo build -p cezero-plugin-demo -p cezero-plugin-nginx --release
        if ($LASTEXITCODE -ne 0) { throw "编译失败（exit $LASTEXITCODE）" }
    } finally {
        Pop-Location
    }
} else {
    Write-Host "`n[1/5] 跳过编译（-SkipBuild）" -ForegroundColor DarkGray
}

$DemoDll  = Join-Path $Root 'target/release/cezero_plugin_demo.dll'
$NginxDll = Join-Path $Root 'target/release/cezero_plugin_nginx.dll'

foreach ($f in @($DemoDll, $NginxDll)) {
    if (-not (Test-Path $f)) { throw "缺少编译产物: $f（先去掉 -SkipBuild 编译一次）" }
}

# ---------------------------------------------------------------- 准备目录

Write-Host "`n[2/5] 准备目录..." -ForegroundColor Yellow

$Stage = Join-Path $OutDir $Name
if (Test-Path $Stage) { Remove-Item $Stage -Recurse -Force }
$Release = Join-Path $Stage 'release'
$Sdk     = Join-Path $Stage 'plugin-sdk'
$DemoPkg = Join-Path $Stage 'demo-package'
New-Item -ItemType Directory -Path $Release, $Sdk, $DemoPkg -Force | Out-Null

# ---------------------------------------------------------------- 面板本体

Write-Host "`n[3/5] 拷贝面板本体..." -ForegroundColor Yellow

# exe 从开发用的面板目录取（那边已是最新构建）
$Exe = Join-Path $Root 'cezero-panel/cezero-panel.exe'
if (-not (Test-Path $Exe)) {
    $Exe = Join-Path $Root '../CeZero_Panel/target/release/cezero-panel.exe'
}
if (-not (Test-Path $Exe)) { throw "找不到 cezero-panel.exe，请先构建面板" }

Copy-Item $Exe (Join-Path $Release 'cezero-panel.exe') -Force
Write-Host "  cezero-panel.exe  $([math]::Round((Get-Item $Exe).Length/1MB, 2)) MB"

# 干净版：只带 exe，不带 logs/config/data/www（首次启动会自己生成）

# ---------------------------------------------------------------- 插件 SDK

Write-Host "`n[4/5] 拷贝插件 SDK..." -ForegroundColor Yellow

# SDK 只包含开发者需要的东西：ABI + 示例 + Nginx 插件 + 工作区清单
Copy-Item (Join-Path $Root 'Cargo.toml')  (Join-Path $Sdk 'Cargo.toml')  -Force
Copy-Item (Join-Path $Root 'Cargo.lock')  (Join-Path $Sdk 'Cargo.lock')  -Force
Copy-Item (Join-Path $Root 'LICENSE')     (Join-Path $Sdk 'LICENSE')     -Force

# crates/cezero-plugin-abi
$AbiDst = Join-Path $Sdk 'crates/cezero-plugin-abi'
New-Item -ItemType Directory -Path $AbiDst -Force | Out-Null
Copy-Item (Join-Path $Root 'crates/cezero-plugin-abi/Cargo.toml') $AbiDst -Force
Copy-Item (Join-Path $Root 'crates/cezero-plugin-abi/src') $AbiDst -Recurse -Force

# examples/plugin-demo（排除 target）
$DemoDst = Join-Path $Sdk 'examples/plugin-demo'
New-Item -ItemType Directory -Path $DemoDst -Force | Out-Null
foreach ($item in @('Cargo.toml', 'plugin.toml', 'README.md', 'src', 'ui')) {
    $src = Join-Path $Root "examples/plugin-demo/$item"
    if (Test-Path $src) { Copy-Item $src $DemoDst -Recurse -Force }
}

# plugins/nginx（完整插件源码，含 UI 与安装包）
$NginxDst = Join-Path $Sdk 'plugins/nginx'
New-Item -ItemType Directory -Path $NginxDst -Force | Out-Null
foreach ($item in @('Cargo.toml', 'plugin.toml', 'src', 'ui')) {
    $src = Join-Path $Root "plugins/nginx/$item"
    if (Test-Path $src) { Copy-Item $src $NginxDst -Recurse -Force }
}

# 清理可能混进来的构建产物
Get-ChildItem $Sdk -Recurse -Directory -Filter 'target' -ErrorAction SilentlyContinue |
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue

Write-Host "  crates/cezero-plugin-abi"
Write-Host "  examples/plugin-demo"
Write-Host "  plugins/nginx"

# ---------------------------------------------------------------- 示例插件包

Write-Host "`n[5/5] 打包示例插件..." -ForegroundColor Yellow

# demo 安装包：plugin.toml + demo.dll + ui/
$DemoStage = Join-Path $OutDir '_demo-stage'
if (Test-Path $DemoStage) { Remove-Item $DemoStage -Recurse -Force }
New-Item -ItemType Directory -Path $DemoStage -Force | Out-Null

Copy-Item (Join-Path $Root 'examples/plugin-demo/plugin.toml') $DemoStage -Force
Copy-Item $DemoDll (Join-Path $DemoStage 'demo.dll') -Force
Copy-Item (Join-Path $Root 'examples/plugin-demo/ui') (Join-Path $DemoStage 'ui') -Recurse -Force

$DemoZip = Join-Path $DemoPkg "demo-$Version.zip"
if (Test-Path $DemoZip) { Remove-Item $DemoZip -Force }
Compress-Archive -Path (Join-Path $DemoStage '*') -DestinationPath $DemoZip -CompressionLevel Optimal
Remove-Item $DemoStage -Recurse -Force
Write-Host "  demo-$Version.zip  $([math]::Round((Get-Item $DemoZip).Length/1KB, 0)) KB"

# ---------------------------------------------------------------- 说明文档

Copy-Item (Join-Path $Root 'tools/devkit-README.md') (Join-Path $Stage 'README.md') -Force

# ---------------------------------------------------------------- 汇总

$Files = Get-ChildItem $Stage -Recurse -File
$TotalKb = [math]::Round(($Files | Measure-Object Length -Sum).Sum / 1KB, 0)

Write-Host "`n=== 完成 ===" -ForegroundColor Green
Write-Host "目录: $Stage"
Write-Host "文件: $($Files.Count) 个，共 $TotalKb KB"

# 打成 zip 方便分发
$Zip = Join-Path $OutDir "$Name-$Version-$Stamp.zip"
if (Test-Path $Zip) { Remove-Item $Zip -Force }
Compress-Archive -Path $Stage -DestinationPath $Zip -CompressionLevel Optimal
Write-Host "压缩包: $Zip  ($([math]::Round((Get-Item $Zip).Length/1KB, 0)) KB)" -ForegroundColor Cyan
