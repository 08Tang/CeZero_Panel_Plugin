# 打包 Nginx 插件安装包（cezero-nginx-plugin-<版本>.zip）
#
# 产物结构（面板「插件 → 安装插件」可直接装）：
#   plugin.toml        插件清单
#   nginx.dll          插件实现
#   nginx.zip          Nginx 便携版安装包（离线安装用）
#   ui/*.html          插件页面
#   ui/nginx.svg       插件图标
#   README.md          安装说明
#
# 用法（在 Nginx-plugin 仓库根目录）：
#   pwsh -File tools/package-plugin.ps1
#
# 可选参数：
#   -OutDir     输出目录，默认 <仓库>/dist
#   -SkipBuild  跳过编译，直接用现有产物
#   -NoBundle   不打包内置的 nginx.zip（产物会小很多，安装时需另选安装包）
#
# 注意：这个脚本**不碰** plugins/nginx/runtime/，
# 那是本机的运行数据（已安装的 Nginx、站点、证书、日志），
# 绝不能打进安装包 —— 否则用户装完会拿到别人的配置和站点。

[CmdletBinding()]
param(
    [string]$OutDir,
    [switch]$SkipBuild,
    [switch]$NoBundle
)

$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $Root 'dist' }

$PluginDir = Join-Path $Root 'plugins/nginx'
$Manifest  = Join-Path $PluginDir 'plugin.toml'

if (-not (Test-Path $Manifest)) { throw "找不到插件清单: $Manifest" }

# 版本号从 plugin.toml 读，避免脚本里再写一份对不上
$Version = (Select-String -Path $Manifest -Pattern '^version\s*=\s*"([^"]+)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value
if (-not $Version) { throw "无法从 plugin.toml 读取 version" }

$Name = 'cezero-nginx-plugin'
$Stamp = Get-Date -Format 'yyyyMMdd'

Write-Host "=== 打包 $Name $Version ===" -ForegroundColor Cyan
Write-Host "仓库: $Root"
Write-Host "输出: $OutDir"

# ---------------------------------------------------------------- 编译

if (-not $SkipBuild) {
    Write-Host "`n[1/4] 编译插件..." -ForegroundColor Yellow
    Push-Location $Root
    try {
        cargo build -p cezero-plugin-nginx --release
        if ($LASTEXITCODE -ne 0) { throw "编译失败（exit $LASTEXITCODE）" }
    } finally {
        Pop-Location
    }
} else {
    Write-Host "`n[1/4] 跳过编译（-SkipBuild）" -ForegroundColor DarkGray
}

$Dll = Join-Path $Root 'target/release/cezero_plugin_nginx.dll'
if (-not (Test-Path $Dll)) {
    throw "缺少编译产物: $Dll（先去掉 -SkipBuild 编译一次）"
}

# ---------------------------------------------------------------- 准备目录

Write-Host "`n[2/4] 准备目录..." -ForegroundColor Yellow

$Stage = Join-Path $OutDir "_plugin-stage-$Name"
if (Test-Path $Stage) { Remove-Item $Stage -Recurse -Force }
New-Item -ItemType Directory -Path $Stage -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $Stage 'ui') -Force | Out-Null

# ---------------------------------------------------------------- 组装

Write-Host "`n[3/4] 组装插件包..." -ForegroundColor Yellow

# 清单
Copy-Item $Manifest (Join-Path $Stage 'plugin.toml') -Force

# 动态库（面板约定 lib.file = "nginx" -> nginx.dll）
Copy-Item $Dll (Join-Path $Stage 'nginx.dll') -Force
Write-Host "  nginx.dll  $([math]::Round((Get-Item $Dll).Length/1KB, 0)) KB"

# 页面与图标：只拷 ui/ 下的文件，排除任何 runtime 残留
$UiSrc = Join-Path $PluginDir 'ui'
if (-not (Test-Path $UiSrc)) { throw "找不到 UI 目录: $UiSrc" }
$UiFiles = Get-ChildItem $UiSrc -File -Recurse
foreach ($f in $UiFiles) {
    $rel = $f.FullName.Substring($UiSrc.Length).TrimStart('\', '/')
    $dst = Join-Path (Join-Path $Stage 'ui') $rel
    $dstDir = Split-Path -Parent $dst
    if (-not (Test-Path $dstDir)) { New-Item -ItemType Directory -Path $dstDir -Force | Out-Null }
    Copy-Item $f.FullName $dst -Force
}
Write-Host "  ui/  $($UiFiles.Count) 个文件"

# 内置 Nginx 安装包（可选）
#
# 源码目录通常不存这个 2.7MB 的二进制（不进 git），
# 所以再往部署目录找一遍。
if (-not $NoBundle) {
    $Candidates = @(
        (Join-Path $PluginDir 'nginx.zip')
    )
    $Candidates += (Get-ChildItem $PluginDir -Filter 'nginx-*.zip' -File -ErrorAction SilentlyContinue |
        Select-Object -ExpandProperty FullName)

    # 部署目录（本机已装过的插件目录里通常有）
    $Deployed = Join-Path $Root 'cezero-panel/plugins/nginx'
    $Candidates += (Join-Path $Deployed 'nginx.zip')
    $Candidates += (Join-Path $Root 'cezero-panel/nginx-1.31.10.zip')

    $Pkg = $Candidates | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
    if ($Pkg) {
        Copy-Item $Pkg (Join-Path $Stage 'nginx.zip') -Force
        Write-Host "  nginx.zip  $([math]::Round((Get-Item $Pkg).Length/1MB, 2)) MB（离线安装用）"
        Write-Host "             来源: $Pkg" -ForegroundColor DarkGray
    } else {
        Write-Host "  未找到 nginx.zip，跳过内置安装包" -ForegroundColor DarkYellow
        Write-Host "  （安装时会要求用户选择本机的 nginx-*.zip）" -ForegroundColor DarkYellow
    }
} else {
    Write-Host "  跳过内置安装包（-NoBundle）" -ForegroundColor DarkGray
}

# 说明文档
$Readme = Join-Path $Root 'tools/plugin-README.md'
if (Test-Path $Readme) {
    Copy-Item $Readme (Join-Path $Stage 'README.md') -Force
}

# ---------------------------------------------------------------- 打包

Write-Host "`n[4/4] 压缩..." -ForegroundColor Yellow

# 先打成不带版本号的中间包，再改名 —— 这样 zip 内部是平铺的
# （plugin.toml 在根），面板的安装器直接能识别。
$Zip = Join-Path $OutDir "$Name-$Version-$Stamp.zip"
if (Test-Path $Zip) { Remove-Item $Zip -Force }

Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $Stage,
    $Zip,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $false   # 不包含顶层目录
)

Remove-Item $Stage -Recurse -Force

$Files = (Get-ChildItem $OutDir -Filter "$Name-$Version-$Stamp.zip").Count
$Size = [math]::Round((Get-Item $Zip).Length/1MB, 2)

Write-Host "`n=== 完成 ===" -ForegroundColor Green
Write-Host "压缩包: $Zip"
Write-Host "大小:   $Size MB"
Write-Host "`n安装方式：面板 → 插件 → 安装插件 → 选择这个 zip" -ForegroundColor Cyan
