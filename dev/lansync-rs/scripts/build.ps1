# 本地构建脚本（Windows PowerShell）
#
# 本机是 x86_64-pc-windows-gnu 工具链。wry 0.37 这一代依赖预生成的
# Windows 导入库，Rust 自带 rust-mingw 的 binutils 就够用；脚本仍把它
# 临时加进 PATH，避免链接阶段找不到 dlltool。
#
# 用法（在 dev/lansync-rs 目录）：
#   powershell -ExecutionPolicy Bypass -File scripts\build.ps1
#
# 产物输出到项目根 dist/：
#   lan-sync.exe / LanSync.exe（同字节兼容副本）/ WebView2Loader.dll / SHA256SUMS.txt

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$projectRoot = Split-Path -Parent (Split-Path -Parent $root)
$distDir = Join-Path $projectRoot 'dist'

$toolchain = Join-Path $env:USERPROFILE '.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained'
if (Test-Path $toolchain) {
  $env:PATH = "$toolchain;$env:PATH"
  Write-Host "已加入自带 binutils：$toolchain"
} else {
  Write-Host "未找到 GNU 自带的 binutils（可能用的是 MSVC 工具链），直接构建。"
}

Push-Location $root
try {
  Write-Host "正在构建（release）…"
  cargo build --release
  if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（退出码 $LASTEXITCODE）" }

  $exe = Join-Path $root 'target\release\lan-sync.exe'
  if (-not (Test-Path $exe)) { throw "未找到构建产物：$exe" }

  if (-not (Test-Path $distDir)) { New-Item -ItemType Directory -Path $distDir | Out-Null }
  Copy-Item $exe (Join-Path $distDir 'lan-sync.exe') -Force
  # 兼容旧名：同字节副本，旧安装/服务/快捷方式按旧名精确匹配时仍可用。
  Copy-Item $exe (Join-Path $distDir 'LanSync.exe') -Force
  # wry 在 Windows 上动态加载这个 DLL，必须和 exe 同目录。
  Copy-Item (Join-Path $root 'assets\WebView2Loader.dll') (Join-Path $distDir 'WebView2Loader.dll') -Force

  # 校验文件：小写 SHA256 + 两个空格 + 文件名，LF 换行。
  $hashes = Get-ChildItem -LiteralPath $distDir -File |
    Where-Object { $_.Name -ne 'SHA256SUMS.txt' -and $_.Extension -ne '.zip' } |
    Sort-Object Name |
    ForEach-Object {
      $h = (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLower()
      "$h  $($_.Name)"
    }
  $sumFile = Join-Path $distDir 'SHA256SUMS.txt'
  [System.IO.File]::WriteAllText($sumFile, (($hashes -join "`n") + "`n"), [System.Text.Encoding]::ASCII)

  # 便携包：2.0.0 首次从旧版升级需要手动安装一次（旧更新器不会带 DLL）。
  $versionLine = Select-String -LiteralPath (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
  $version = $versionLine.Matches[0].Groups[1].Value
  $zip = Join-Path $distDir "lan-sync-portable-$version.zip"
  Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue
  Compress-Archive -Path @(
    (Join-Path $distDir 'lan-sync.exe'),
    (Join-Path $distDir 'LanSync.exe'),
    (Join-Path $distDir 'WebView2Loader.dll'),
    (Join-Path $distDir 'SHA256SUMS.txt')
  ) -DestinationPath $zip -CompressionLevel Optimal -Force

  Write-Host "构建完成：$distDir"
  Get-ChildItem -LiteralPath $distDir -File | ForEach-Object {
    Write-Host ("  " + $_.Name)
  }
} finally {
  Pop-Location
}