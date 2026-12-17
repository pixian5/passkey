param(
    [ValidateSet('debug', 'release')][string]$Profile = 'release',
    [string]$Destination
)
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$version = (Get-Content -LiteralPath (Join-Path $repoRoot 'VERSION') -Raw).Trim()
if (-not $Destination) {
    $Destination = Join-Path $env:LOCALAPPDATA "PassDesktop-dev/$version"
}
$manifest = Join-Path $repoRoot 'apps/codex-tauri/src-tauri/Cargo.toml'
$targetRoot = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repoRoot 'apps/codex-tauri/src-tauri/target' }
$arguments = @('build', '--manifest-path', $manifest, '--locked')
if ($Profile -eq 'release') { $arguments += '--release' }

# GNU windres（Windows 资源编译器）和 gcc/cc1 必须来自同一套 MinGW。
# 某些开发环境会把其他 DLL 目录放在 PATH 前面，导致资源预处理失败。
$pathEntries = @($env:PATH -split [IO.Path]::PathSeparator | Where-Object { $_ })
$toolchainBin = $pathEntries | Where-Object {
    (Test-Path -LiteralPath (Join-Path $_ 'windres.exe')) -and
    (Test-Path -LiteralPath (Join-Path $_ 'gcc.exe')) -and
    (Test-Path -LiteralPath (Join-Path $_ '..\lib\gcc'))
} | Select-Object -First 1
if ($toolchainBin) {
    $env:PATH = @($toolchainBin) + @($pathEntries | Where-Object { $_ -ne $toolchainBin }) -join [IO.Path]::PathSeparator
    Write-Output "已将 MinGW 工具链置于 PATH 首位：$toolchainBin"
}

# 编译和资源准备在后台命令执行，脚本不启动窗口或替换正在运行的用户程序。
& npm --prefix (Join-Path $repoRoot 'apps/codex-tauri') run prepare:dist
if ($LASTEXITCODE -ne 0) { throw '前端资源构建失败' }
& cargo @arguments
if ($LASTEXITCODE -ne 0) { throw 'Windows 桌面构建失败' }
$binary = Join-Path $targetRoot "$Profile/codex-tauri.exe"
if (-not (Test-Path -LiteralPath $binary)) { throw "桌面程序不存在：$binary" }
New-Item -ItemType Directory -Path $Destination -Force | Out-Null
Copy-Item -LiteralPath $binary -Destination (Join-Path $Destination 'PassDesktop.exe')
# GNU 产物动态链接加载器；MSVC 产物可同样携带微软原包加载器。
$architecture = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
$loaders = Get-ChildItem -LiteralPath (Join-Path $targetRoot "$Profile/build") -Recurse -File -Filter 'WebView2Loader.dll' |
    Where-Object { $_.Directory.Name -eq $architecture } |
    Sort-Object LastWriteTimeUtc -Descending
if (-not $loaders) { throw '构建缓存中没有对应架构的 WebView2Loader.dll' }
Copy-Item -LiteralPath $loaders[0].FullName -Destination (Join-Path $Destination 'WebView2Loader.dll')
& node (Join-Path $repoRoot 'scripts/test_desktop_protection_cli.mjs') (Join-Path $Destination 'PassDesktop.exe')
if ($LASTEXITCODE -ne 0) { throw '实际桌面程序恢复验收失败' }
Write-Output "PASS_WINDOWS_PORTABLE_BUILD_OK $Destination"
